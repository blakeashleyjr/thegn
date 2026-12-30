//! SQLite implementation of the automation state/audit seam (schema v64).

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::automation::EventKey;
use crate::db::Db;
use crate::store::{
    AutomationAdmission, AutomationRunRow, AutomationStateRow, AutomationStore, NewAutomationRun,
};

const MAX_AUDIT_QUERY: usize = 1_000;
const MAX_RETENTION_PER_RULE: usize = 10_000;
/// A started run older than this is presumed orphaned by a crash and no
/// longer blocks its rule (`automation_run_in_flight`).
const IN_FLIGHT_WINDOW_SECS: i64 = 6 * 3_600;
/// The `producer_leases` slot of the headless Lead turn. Not a
/// `ProducerKind`, so every producer listing skips the row.
const LEAD_TURN_SLOT: &str = "lead_turn";

impl AutomationStore for Db {
    fn automation_state(&self, rule_id: &str) -> Result<Option<AutomationStateRow>> {
        match self.automation_state_ledger(rule_id)? {
            None => Ok(None),
            Some(Ok(row)) => Ok(Some(row)),
            Some(Err(error)) => Err(error),
        }
    }

    fn automation_rule_ledger_readable(&self, rule_id: &str) -> Result<bool> {
        Ok(matches!(
            self.automation_state_ledger(rule_id)?,
            None | Some(Ok(_))
        ))
    }

    fn put_automation_state(&self, state: &AutomationStateRow) -> Result<()> {
        let recent = serde_json::to_string(&state.recent_fires)?;
        let actions = serde_json::to_string(&state.action_fires)?;
        let keys = serde_json::to_string(&state.once_keys)?;
        self.conn().execute(
            "INSERT INTO automation_state \
               (rule_id, enabled_override, last_fired_at, recent_fires_json, \
                action_fires_json, once_keys_json, updated_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7) \
             ON CONFLICT(rule_id) DO UPDATE SET \
               enabled_override=excluded.enabled_override, \
               last_fired_at=excluded.last_fired_at, \
               recent_fires_json=excluded.recent_fires_json, \
               action_fires_json=excluded.action_fires_json, \
               once_keys_json=excluded.once_keys_json, \
               updated_at=excluded.updated_at",
            params![
                state.rule_id,
                state.enabled_override.map(i64::from),
                state.last_fired_at,
                recent,
                actions,
                keys,
                state.updated_at,
            ],
        )?;
        Ok(())
    }

    fn admit_automation_event(
        &self,
        rules: &[crate::automation::AutomationRule],
        event: &crate::automation::AutomationEvent,
        now: i64,
    ) -> Result<Vec<AutomationAdmission>> {
        // Most events match no rule: evaluation and the unreadable-ledger
        // audit both skip non-matching rules, so nothing would be written.
        // Do not take the write lock or read every rule's ledger for that.
        if !matches_any_rule(rules, event) {
            return Ok(Vec::new());
        }
        self.conn().execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<Vec<AutomationAdmission>> {
            let ledgers = self.load_rule_ledgers(rules)?;
            let mut admitted = Vec::new();
            for run_id in self.audit_unreadable_ledgers(&ledgers.unreadable, event, now)? {
                admitted.push(AutomationAdmission::Skipped { run_id });
            }
            let decisions =
                crate::automation::evaluate(&ledgers.readable, event, &ledgers.state, now);
            admitted.reserve(decisions.len());
            for decision in decisions {
                match decision {
                    crate::automation::EvaluationDecision::Planned(action) => {
                        self.put_automation_state(&AutomationStateRow {
                            rule_id: action.transition.rule_id.clone(),
                            enabled_override: action.transition.state.enabled_override,
                            last_fired_at: action.transition.state.last_fired_at,
                            recent_fires: action.transition.state.recent_fires.clone(),
                            action_fires: action.transition.state.action_fires.clone(),
                            once_keys: action.transition.state.once_keys.clone(),
                            updated_at: now,
                        })?;
                        let run_id = self.start_automation_run(&NewAutomationRun {
                            rule_id: action.rule_id.clone(),
                            event_id: event.id.clone(),
                            event_key: action.event_key.0.clone(),
                            trigger_kind: event.kind.as_str().into(),
                            event_summary: bounded(event.message.as_deref().unwrap_or_default()),
                            action_cap: action.cap.clone(),
                            action_summary: bounded(&format!(
                                "{} {:?}",
                                action.cap,
                                action.params.keys()
                            )),
                            started_at: now,
                            autonomy: Some(action.autonomy.as_str().to_string()),
                        })?;
                        admitted.push(AutomationAdmission::Planned {
                            action: Box::new(action),
                            run_id,
                        });
                    }
                    crate::automation::EvaluationDecision::Skipped {
                        rule_id,
                        event_key,
                        reason,
                    } => {
                        let run_id = self.start_automation_run(&NewAutomationRun {
                            rule_id,
                            event_id: event.id.clone(),
                            event_key: event_key.0,
                            trigger_kind: event.kind.as_str().into(),
                            event_summary: bounded(event.message.as_deref().unwrap_or_default()),
                            action_cap: String::new(),
                            action_summary: String::new(),
                            started_at: now,
                            autonomy: None,
                        })?;
                        let reason = skip_reason_label(&reason);
                        self.finish_automation_run(run_id, "skipped", Some(&reason), None, now)?;
                        admitted.push(AutomationAdmission::Skipped { run_id });
                    }
                }
            }
            Ok(admitted)
        })();
        match result {
            Ok(admitted) => {
                self.conn().execute_batch("COMMIT")?;
                Ok(admitted)
            }
            Err(error) => {
                let _ = self.conn().execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    fn audit_skipped_automation_event(
        &self,
        rules: &[crate::automation::AutomationRule],
        event: &crate::automation::AutomationEvent,
        now: i64,
        skip: crate::automation::SkipReason,
    ) -> Result<usize> {
        if !matches_any_rule(rules, event) {
            return Ok(0);
        }
        let ledgers = self.load_rule_ledgers(rules)?;
        let mut written = self
            .audit_unreadable_ledgers(&ledgers.unreadable, event, now)?
            .len();
        let decisions = crate::automation::skipped_decisions(
            crate::automation::evaluate(&ledgers.readable, event, &ledgers.state, now),
            skip,
        );
        for decision in decisions {
            let crate::automation::EvaluationDecision::Skipped {
                rule_id,
                event_key,
                reason,
            } = decision
            else {
                // skipped_decisions never returns a plan.
                continue;
            };
            let run_id = self.start_automation_run(&NewAutomationRun {
                rule_id,
                event_id: event.id.clone(),
                event_key: event_key.0,
                trigger_kind: event.kind.as_str().into(),
                event_summary: bounded(event.message.as_deref().unwrap_or_default()),
                action_cap: String::new(),
                action_summary: String::new(),
                started_at: now,
                autonomy: None,
            })?;
            self.finish_automation_run(
                run_id,
                "skipped",
                Some(&skip_reason_label(&reason)),
                None,
                now,
            )?;
            written += 1;
        }
        Ok(written)
    }

    fn automation_run_in_flight(&self, rule_id: &str, now: i64) -> Result<bool> {
        let since = now.saturating_sub(IN_FLIGHT_WINDOW_SECS);
        let live: i64 = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM automation_runs \
               WHERE rule_id=?1 AND finished_at IS NULL AND started_at > ?2)",
            params![rule_id, since],
            |row| row.get(0),
        )?;
        Ok(live != 0)
    }

    fn start_automation_run(&self, run: &NewAutomationRun) -> Result<i64> {
        self.conn().execute(
            "INSERT INTO automation_runs \
               (rule_id,event_id,event_key,trigger_kind,event_summary,action_cap, \
                action_summary,outcome,started_at,autonomy) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,'started',?8,?9)",
            params![
                run.rule_id,
                run.event_id,
                run.event_key,
                run.trigger_kind,
                run.event_summary,
                run.action_cap,
                run.action_summary,
                run.started_at,
                run.autonomy,
            ],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    fn finish_automation_run(
        &self,
        id: i64,
        outcome: &str,
        skip_reason: Option<&str>,
        error: Option<&str>,
        finished_at: i64,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE automation_runs SET outcome=?2, skip_reason=?3, error=?4, finished_at=?5 \
             WHERE id=?1",
            params![id, outcome, skip_reason, error, finished_at],
        )?;
        Ok(())
    }

    fn automation_runs(
        &self,
        rule_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AutomationRunRow>> {
        let limit =
            i64::try_from(limit.clamp(1, MAX_AUDIT_QUERY)).unwrap_or(MAX_AUDIT_QUERY as i64);
        let mut stmt = self.conn().prepare(
            "SELECT id,rule_id,event_id,event_key,trigger_kind,event_summary,action_cap, \
                    action_summary,outcome,skip_reason,error,started_at,finished_at,autonomy \
             FROM automation_runs \
             WHERE (?1 IS NULL OR rule_id=?1) \
             ORDER BY started_at DESC, id DESC LIMIT ?2",
        )?;
        Ok(stmt
            .query_map(params![rule_id, limit], run_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn lead_automation_runs(&self, limit: usize, now_secs: i64) -> Result<Vec<AutomationRunRow>> {
        let limit =
            i64::try_from(limit.clamp(1, MAX_AUDIT_QUERY)).unwrap_or(MAX_AUDIT_QUERY as i64);
        let prefix = crate::automation_authoring::LEAD_RULE_PREFIX;
        let mut stmt = self.conn().prepare(
            "SELECT id,rule_id,event_id,event_key,trigger_kind,event_summary,action_cap, \
                    action_summary,outcome,skip_reason,error,started_at,finished_at,autonomy \
             FROM automation_runs \
             WHERE (substr(rule_id,1,length(?1))=?1 OR action_cap='lead.wake') \
               AND outcome NOT IN ('skipped','dropped') \
             ORDER BY started_at DESC, id DESC LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(params![prefix, limit], run_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // The history window is capped, but an unfinished wake must remain
        // visible even when newer Lead rows fill that window.
        let mut active = self.conn().prepare(
            "SELECT id,rule_id,event_id,event_key,trigger_kind,event_summary,action_cap, \
                    action_summary,outcome,skip_reason,error,started_at,finished_at,autonomy \
             FROM automation_runs \
             WHERE action_cap='lead.wake' AND outcome='started' AND finished_at IS NULL \
               AND started_at > ?1 AND started_at <= ?2 \
             ORDER BY started_at DESC, id DESC LIMIT 1",
        )?;
        let active_rows = active
            .query_map(
                params![
                    now_secs.saturating_sub(crate::lead_bar::HEADLESS_FLIGHT_SECS),
                    now_secs
                ],
                run_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if let Some(run) = active_rows.into_iter().next()
            && !rows.iter().any(|row| row.id == run.id)
        {
            rows.push(run);
        }
        Ok(rows)
    }

    fn automation_budget_usage(
        &self,
        now_ms: i64,
    ) -> Result<crate::automation_budget::BudgetUsage> {
        let conn = self.conn();
        let (active, all): (i64, i64) = conn.query_row(
            &format!(
                "SELECT COUNT(DISTINCT CASE WHEN {LANE_ROW} THEN issue_id END), \
                        COUNT(CASE WHEN session_id IS NOT NULL AND session_id <> '' THEN 1 END) \
                 FROM agent_dispatches WHERE {}",
                occupied_dispatch_sql()
            ),
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        // An issue-autopilot run holds a lane until it reaches a terminal
        // state (THE-2196; `AutopilotState::is_terminal`, pinned by a test).
        let autopilot: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM autopilot_runs WHERE state NOT IN ({})",
                sql_list(&AUTOPILOT_TERMINAL_STATES)
            ),
            [],
            |row| row.get(0),
        )?;
        let since_secs = (now_ms / 1000).saturating_sub(DAY_SECS);
        // A `pipeline.start`, `autopilot.run`, `agents.run`, or Lead's first
        // manual open (`lead:manual`) still in flight (`started`) is about to
        // open a lane with no dispatch or autopilot row yet: it holds a lane
        // slot. A later-stage manual open is excluded below. Like
        // `automation_run_in_flight`, a started row older than
        // IN_FLIGHT_WINDOW_SECS is a crash orphan and no longer holds a lane
        // (it still counts as a spawn below for the full 24 h).
        let in_flight_since = (now_ms / 1000).saturating_sub(IN_FLIGHT_WINDOW_SECS);
        let lanes_in_flight: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM automation_runs \
                 WHERE (action_cap IN ('pipeline.start','autopilot.run') \
                        OR action_cap = 'agents.run' OR rule_id = 'lead:manual') \
                   AND outcome = 'started' AND NOT {PROPOSE_ONLY} \
                   AND NOT {LEAD_NEXT_STAGE} AND started_at > ?1"
            ),
            params![in_flight_since],
            |row| row.get(0),
        )?;
        // automation_runs.started_at is unix seconds (see `now()` callers and
        // the six-hour IN_FLIGHT_WINDOW_SECS). Runs still in flight
        // (`started`) count as well as succeeded ones, so several rules on one
        // event (or concurrent events) cannot each see the same free slot and
        // together spawn past the limit. `failed` and `timed_out` runs count
        // too: a spawning action that timed out (or failed after its side
        // effect) may still have started a session. A later stage of a lane is
        // not a spawn, whether the executor or a Lead opened it: the lane's
        // own start already is one (THE-4063).
        let runs: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM automation_runs \
                 WHERE action_cap IN ({}) \
                   AND outcome IN ('started','succeeded','failed','timed_out') \
                   AND NOT {PROPOSE_ONLY} AND NOT {LEAD_NEXT_STAGE} AND started_at >= ?1",
                sql_list(&SPAWN_CAPS)
            ),
            params![since_secs],
            |row| row.get(0),
        )?;
        let clamp = |n: i64| u32::try_from(n.max(0)).unwrap_or(u32::MAX);
        Ok(crate::automation_budget::BudgetUsage {
            active_lanes: clamp(
                active
                    .saturating_add(lanes_in_flight)
                    .saturating_add(autopilot),
            ),
            all_lanes: clamp(all),
            spawns_24h: clamp(runs),
        })
    }

    fn prune_automation_runs(&self, retain_per_rule: usize) -> Result<usize> {
        let retain = i64::try_from(retain_per_rule.clamp(1, MAX_RETENTION_PER_RULE))
            .unwrap_or(MAX_RETENTION_PER_RULE as i64);
        // This runs after every admitted event and every finished run, and
        // almost always has nothing to delete. One walk of the
        // (rule_id, started_at, id) index finds the rules over retention;
        // only those pay for an immediate transaction, a cutoff seek and a
        // ranged delete. (Counting the newer rows for every stored row was
        // quadratic per rule.)
        let conn = self.conn();
        let over: Vec<rusqlite::types::Value> = conn
            .prepare("SELECT rule_id FROM automation_runs GROUP BY rule_id HAVING COUNT(*) > ?1")?
            .query_map(params![retain], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if over.is_empty() {
            return Ok(0);
        }
        // Cutoffs and deletes share one immediate transaction so each cutoff
        // is calculated against the rows this pass deletes, another prune
        // cannot slip in between them, and a failed delete rolls back every
        // earlier rule's deletes too.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let deleted = {
            // The oldest row a rule keeps: its `retain`-th newest. Exactly
            // the rows ordered after it have `retain` or more newer rows.
            let mut cutoff = tx.prepare(
                "SELECT started_at, id FROM automation_runs WHERE rule_id=?1 \
                 ORDER BY started_at DESC, id DESC LIMIT 1 OFFSET ?2",
            )?;
            // Never prune a row the budget still counts (6e): a spawn row
            // inside the rolling 24 h window, or a run still in flight.
            // Skipped/dropped rows and a `pipeline.start` at `propose` are
            // not spawns, so they stay bounded. Pruning a counted row would
            // free a budget slot that was really spent.
            let mut delete = tx.prepare(&format!(
                "DELETE FROM automation_runs \
                 WHERE rule_id=?1 \
                   AND (started_at < ?2 OR (started_at = ?2 AND id < ?3)) \
                   AND outcome <> 'started' \
                   AND NOT (action_cap IN ({}) \
                            AND outcome IN ('started','succeeded','failed','timed_out') \
                            AND NOT {PROPOSE_ONLY} AND NOT {LEAD_NEXT_STAGE} \
                            AND started_at >= CAST(strftime('%s','now') AS INTEGER) - ?4)",
                sql_list(&SPAWN_CAPS)
            ))?;
            let mut deleted = 0;
            for rule_id in over {
                let oldest_kept = cutoff
                    .query_row(params![rule_id, retain - 1], |row| {
                        Ok((
                            row.get::<_, rusqlite::types::Value>(0)?,
                            row.get::<_, i64>(1)?,
                        ))
                    })
                    .optional()?;
                // A concurrent prune already brought this rule under
                // retention.
                let Some((started_at, id)) = oldest_kept else {
                    continue;
                };
                deleted += delete.execute(params![rule_id, started_at, id, DAY_SECS])?;
            }
            deleted
        };
        tx.commit()?;
        Ok(deleted)
    }
}

/// Every rule's ledger, split into the rules whose ledger is readable (with
/// their state) and the ones whose stored row is corrupt.
struct RuleLedgers {
    readable: Vec<crate::automation::AutomationRule>,
    state: crate::automation::EvaluationState,
    unreadable: Vec<(crate::automation::AutomationRule, anyhow::Error)>,
}

impl Db {
    /// Whether dispatch row `id` is a later stage of a lane that already ran:
    /// an earlier row of the same issue, in the same worktree or as its
    /// parent, was bound to a session. Only the daemon and the launch path
    /// bind sessions (a Lead's `dispatches.put` cannot name one), so recording
    /// rows alone never makes an open look like a next stage. A missing row
    /// continues nothing.
    pub fn dispatch_continues_lane(&self, id: i64) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_dispatches cur \
               JOIN agent_dispatches prev ON prev.issue_id = cur.issue_id \
                AND prev.id < cur.id \
                AND (prev.worktree_path = cur.worktree_path OR prev.id = cur.parent_id) \
             WHERE cur.id = ?1 AND COALESCE(prev.session_id,'') <> '')",
            params![id],
            |row| row.get(0),
        )?)
    }

    /// Take the single headless Lead turn slot for `caller` (that turn's own
    /// `lead:wake/<run_id>` label) until `now_ms + ttl_ms`. One atomic
    /// statement, so it is exclusive across every process sharing this
    /// database. `Ok(false)` while another turn's lease is live; a crashed
    /// holder's slot frees at its expiry. There is no renewal: the caller
    /// passes a TTL covering the whole turn.
    pub fn try_acquire_lead_turn(
        &self,
        caller: &str,
        pid: i64,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<bool> {
        let changed = self.conn().execute(
            "INSERT INTO producer_leases \
               (producer, holder, holder_pid, acquired_at_ms, expires_at_ms) \
             VALUES (?1,?2,?3,?4,?5) \
             ON CONFLICT(producer) DO UPDATE SET \
               holder=excluded.holder, \
               holder_pid=excluded.holder_pid, \
               acquired_at_ms=excluded.acquired_at_ms, \
               expires_at_ms=excluded.expires_at_ms \
             WHERE producer_leases.expires_at_ms <= excluded.acquired_at_ms",
            params![
                LEAD_TURN_SLOT,
                caller,
                pid,
                now_ms,
                now_ms.saturating_add(ttl_ms.max(0)),
            ],
        )?;
        Ok(changed == 1)
    }

    /// Whether `caller` still holds a live (unexpired at `now_ms`) lease on the
    /// headless Lead turn slot. A turn checks this before it launches and
    /// while it runs: `false` means a successor may take the slot, so the
    /// turn must stop.
    pub fn lead_turn_held(&self, caller: &str, now_ms: i64) -> Result<bool> {
        let held: Option<i64> = self
            .conn()
            .query_row(
                "SELECT 1 FROM producer_leases \
                 WHERE producer=?1 AND holder=?2 AND expires_at_ms > ?3",
                params![LEAD_TURN_SLOT, caller, now_ms],
                |row| row.get(0),
            )
            .optional()?;
        Ok(held.is_some())
    }

    /// The holder of an ended headless Lead turn slot: its lease expired by
    /// `now_ms`, or its owner released it without confirming that its token
    /// was revoked (`release_lead_turn(.., false)`). The next acquirer revokes
    /// that holder's token before it takes the slot, so an abandoned pairing
    /// never outlives the following turn.
    pub fn ended_lead_turn_holder(&self, now_ms: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT holder FROM producer_leases \
                 WHERE producer=?1 AND expires_at_ms <= ?2",
                params![LEAD_TURN_SLOT, now_ms],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// End `caller`'s hold on the headless Lead turn slot, if it still has
    /// one. `cleaned` is whether its token was revoked: then the row is
    /// deleted; otherwise the row stays, already expired, so the next
    /// acquirer finds the holder via `ended_lead_turn_holder` and finishes
    /// the cleanup. `Ok(false)` when `caller` does not hold the slot (its
    /// lease expired and a later turn took it).
    pub fn release_lead_turn(&self, caller: &str, cleaned: bool) -> Result<bool> {
        let changed = if cleaned {
            self.conn().execute(
                "DELETE FROM producer_leases WHERE producer=?1 AND holder=?2",
                params![LEAD_TURN_SLOT, caller],
            )?
        } else {
            self.conn().execute(
                "UPDATE producer_leases SET expires_at_ms=0 WHERE producer=?1 AND holder=?2",
                params![LEAD_TURN_SLOT, caller],
            )?
        };
        Ok(changed == 1)
    }

    /// One rule's ledger row. The outer `Result` is a database failure; the
    /// inner one is a row that exists but cannot be decoded (a column of the
    /// wrong type, or JSON that does not parse), which is that rule's problem
    /// alone.
    fn automation_state_ledger(&self, rule_id: &str) -> Result<Option<Result<AutomationStateRow>>> {
        let raw = self
            .conn()
            .query_row(
                "SELECT rule_id, enabled_override, last_fired_at, recent_fires_json, \
                        action_fires_json, once_keys_json, updated_at \
                 FROM automation_state WHERE rule_id=?1",
                params![rule_id],
                |row| {
                    Ok((
                        row.get::<_, rusqlite::types::Value>(0)?,
                        row.get::<_, rusqlite::types::Value>(1)?,
                        row.get::<_, rusqlite::types::Value>(2)?,
                        row.get::<_, rusqlite::types::Value>(3)?,
                        row.get::<_, rusqlite::types::Value>(4)?,
                        row.get::<_, rusqlite::types::Value>(5)?,
                        row.get::<_, rusqlite::types::Value>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((rule_id, enabled, last_fired_at, recent, actions, keys, updated_at)) = raw else {
            return Ok(None);
        };
        let decode = || -> Result<AutomationStateRow> {
            let rule_id = Self::ledger_text(rule_id, "automation_state.rule_id")?;
            let enabled =
                Self::ledger_optional_integer(enabled, "automation_state.enabled_override")?;
            let last_fired_at =
                Self::ledger_optional_integer(last_fired_at, "automation_state.last_fired_at")?;
            let recent = Self::ledger_text(recent, "automation_state.recent_fires_json")?;
            let actions = Self::ledger_text(actions, "automation_state.action_fires_json")?;
            let keys = Self::ledger_text(keys, "automation_state.once_keys_json")?;
            let updated_at = Self::ledger_integer(updated_at, "automation_state.updated_at")?;
            Ok(AutomationStateRow {
                rule_id,
                enabled_override: enabled.map(|value| value != 0),
                last_fired_at,
                recent_fires: serde_json::from_str(&recent)
                    .context("automation_state.recent_fires_json")?,
                action_fires: serde_json::from_str::<BTreeMap<String, Vec<i64>>>(&actions)
                    .context("automation_state.action_fires_json")?,
                once_keys: serde_json::from_str::<Vec<EventKey>>(&keys)
                    .context("automation_state.once_keys_json")?,
                updated_at,
            })
        };
        Ok(Some(decode()))
    }

    /// Read the action-wide rate history independently so a malformed
    /// once-key or debounce field cannot erase valid cap usage.
    fn automation_action_fires(&self, rule_id: &str) -> Result<Option<BTreeMap<String, Vec<i64>>>> {
        let raw = self
            .conn()
            .query_row(
                "SELECT action_fires_json FROM automation_state WHERE rule_id=?1",
                params![rule_id],
                |row| row.get::<_, rusqlite::types::Value>(0),
            )
            .optional()?;
        let Some(rusqlite::types::Value::Text(raw)) = raw else {
            return Ok(None);
        };
        Ok(serde_json::from_str(&raw)
            .context("automation_state.action_fires_json")
            .ok())
    }

    /// Check one SQLite value without allowing a bad storage class to escape
    /// the per-ledger decode boundary.
    fn ledger_text(value: rusqlite::types::Value, field: &str) -> Result<String> {
        match value {
            rusqlite::types::Value::Text(value) => Ok(value),
            _ => anyhow::bail!("{field} is not text"),
        }
    }

    fn ledger_optional_integer(value: rusqlite::types::Value, field: &str) -> Result<Option<i64>> {
        match value {
            rusqlite::types::Value::Null => Ok(None),
            rusqlite::types::Value::Integer(value) => Ok(Some(value)),
            _ => anyhow::bail!("{field} is not an integer or NULL"),
        }
    }

    fn ledger_integer(value: rusqlite::types::Value, field: &str) -> Result<i64> {
        match value {
            rusqlite::types::Value::Integer(value) => Ok(value),
            _ => anyhow::bail!("{field} is not an integer"),
        }
    }

    /// Load every rule's ledger. A corrupt row sets only its own rule aside
    /// (fail closed for that rule); a database failure still aborts.
    fn load_rule_ledgers(
        &self,
        rules: &[crate::automation::AutomationRule],
    ) -> Result<RuleLedgers> {
        let mut ledgers = RuleLedgers {
            readable: Vec::with_capacity(rules.len()),
            state: crate::automation::EvaluationState::new(),
            unreadable: Vec::new(),
        };
        for rule in rules {
            match self.automation_state_ledger(&rule.id)? {
                None => ledgers.readable.push(rule.clone()),
                Some(Ok(row)) => {
                    ledgers.state.insert(
                        rule.id.clone(),
                        crate::automation::RuleState {
                            enabled_override: row.enabled_override,
                            last_fired_at: row.last_fired_at,
                            recent_fires: row.recent_fires,
                            action_fires: row.action_fires,
                            once_keys: row.once_keys,
                        },
                    );
                    ledgers.readable.push(rule.clone());
                }
                Some(Err(error)) => {
                    if let Some(action_fires) = self.automation_action_fires(&rule.id)? {
                        ledgers
                            .state
                            .entry(rule.id.clone())
                            .or_default()
                            .action_fires = action_fires;
                    }
                    ledgers.unreadable.push((rule.clone(), error));
                }
            }
        }
        Ok(ledgers)
    }

    /// Audit each unreadable-ledger rule the event would have reached as a
    /// `failed` run, without touching its stored row. Returns the run ids.
    fn audit_unreadable_ledgers(
        &self,
        unreadable: &[(crate::automation::AutomationRule, anyhow::Error)],
        event: &crate::automation::AutomationEvent,
        now: i64,
    ) -> Result<Vec<i64>> {
        let mut ids = Vec::new();
        for (rule, error) in unreadable {
            if !crate::automation::rule_matches_event(rule, event) {
                continue;
            }
            tracing::warn!(
                rule = %rule.id,
                error = %format!("{error:#}"),
                "automation rule skipped: its automation_state ledger is unreadable"
            );
            let run_id = self.start_automation_run(&NewAutomationRun {
                rule_id: rule.id.clone(),
                event_id: event.id.clone(),
                event_key: event.key.0.clone(),
                trigger_kind: event.kind.as_str().into(),
                event_summary: bounded(event.message.as_deref().unwrap_or_default()),
                action_cap: String::new(),
                action_summary: String::new(),
                started_at: now,
                autonomy: None,
            })?;
            let detail = bounded(&format!("unreadable automation_state ledger: {error:#}"));
            self.finish_automation_run(run_id, "failed", None, Some(&detail), now)?;
            ids.push(run_id);
        }
        Ok(ids)
    }
}

/// Whether any rule is a candidate for `event`. When none is, admission and
/// the skip audit have nothing to decide and nothing to write.
fn matches_any_rule(
    rules: &[crate::automation::AutomationRule],
    event: &crate::automation::AutomationEvent,
) -> bool {
    rules
        .iter()
        .any(|rule| crate::automation::rule_matches_event(rule, event))
}

fn run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AutomationRunRow> {
    let skip_reason: Option<String> = row.get(9)?;
    let error: Option<String> = row.get(10)?;
    Ok(AutomationRunRow {
        id: row.get(0)?,
        rule_id: row.get(1)?,
        event_id: row.get(2)?,
        event_key: row.get(3)?,
        trigger_kind: row.get(4)?,
        event_summary: row.get(5)?,
        action_cap: row.get(6)?,
        action_summary: row.get(7)?,
        outcome: row.get(8)?,
        headless_capability_code: skip_reason
            .as_deref()
            .or(error.as_deref())
            .and_then(crate::agent_task::HeadlessCapabilityCode::from_hold_detail),
        skip_reason,
        error,
        started_at: row.get(11)?,
        finished_at: row.get(12)?,
        autonomy: row.get(13)?,
    })
}

/// The dispatch statuses [`crate::issue::AgentDispatchStatus::holds_slot`]
/// holds, as stored tokens. Pinned against `holds_slot` by a test.
const SLOT_DISPATCH_TOKENS: [&str; 3] = ["queued", "spawning", "running"];

/// [`crate::issue::AgentDispatch::occupies_lane`] as a SQL predicate over
/// `agent_dispatches`. Pinned against it by a test.
fn occupied_dispatch_sql() -> String {
    format!(
        "(status IN ({}) AND exit_code IS NULL AND exited_at_ms IS NULL)",
        sql_list(&SLOT_DISPATCH_TOKENS)
    )
}

/// SQL predicate for the one run shape that is not a spawn: a
/// `pipeline.start` at `propose` stores a proposal and starts nothing. Every
/// other spawn cap (`sessions.open`, `lead.wake`, `autopilot.run`) ignores the
/// autonomy ceiling and spawns at `propose` too, so it must still count.
const PROPOSE_ONLY: &str = "(action_cap = 'pipeline.start' AND COALESCE(autonomy,'') = 'propose')";

/// SQL predicate for the run a Lead's manual open of a lane's later stage
/// records: audited, but neither a spawn nor a new lane (THE-4063). The
/// `lead:manual` rule id is reserved, so no rule can produce this shape.
const LEAD_NEXT_STAGE: &str = "(rule_id = 'lead:manual' AND trigger_kind = 'lead_next_stage')";

/// SQL predicate over an occupied `agent_dispatches` row that holds a budgeted
/// lane, whichever launcher started it. A manual row still queued without a
/// session is only recorded work, and an autopilot worker's row is counted
/// through its `autopilot_runs` row instead.
const LANE_ROW: &str = "(automation_rule IS NOT NULL \
     OR ((status <> 'queued' OR COALESCE(session_id,'') <> '') \
         AND NOT EXISTS (SELECT 1 FROM autopilot_runs a \
                         WHERE a.dispatch_id = agent_dispatches.id)))";

/// The automation actions whose succeeded runs count as spawns (6e). A Lead
/// manual open is recorded as `sessions.open` (`rule_id = "lead:manual"`);
/// an autopilot pickup as `autopilot.run` (THE-2196); a Lead lane start as
/// `agents.run` (THE-4051).
const SPAWN_CAPS: [&str; 5] = [
    "pipeline.start",
    "sessions.open",
    "lead.wake",
    "autopilot.run",
    "agents.run",
];

/// The stored [`crate::autopilot::AutopilotState`] tokens that are terminal
/// (`is_terminal`). Pinned against `is_terminal` by a test.
pub(crate) const AUTOPILOT_TERMINAL_STATES: [&str; 3] = ["needs_human", "done", "stopped"];

const DAY_SECS: i64 = 86_400;

fn sql_list(items: &[&str]) -> String {
    items
        .iter()
        .map(|item| format!("'{item}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The audit label of a skip reason: the variant name lowercased (`paused`,
/// `debounced`, `onceperkey`), the vocabulary the audit log has always used.
fn skip_reason_label(reason: &crate::automation::SkipReason) -> String {
    format!("{reason:?}").to_ascii_lowercase()
}

fn bounded(value: &str) -> String {
    value.chars().take(512).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admission_event(
        id: &str,
        key: &str,
        target_rule: Option<&str>,
    ) -> crate::automation::AutomationEvent {
        crate::automation::AutomationEvent {
            id: id.into(),
            occurred_at: 10_000,
            key: EventKey(key.into()),
            kind: crate::automation::AutomationEventKind::Notification,
            target_rule: target_rule.map(str::to_string),
            workspace: None,
            repo: None,
            worktree: None,
            branch: None,
            agent_role: None,
            notification_kind: Some(crate::notification::NotificationKind::TestFailed),
            priority: Some(crate::notification::Priority::Alert),
            source_ref: Some("test".into()),
            message: Some("failed".into()),
            session_id: None,
            pr_checks_passed: None,
            pr_review_requested: None,
            pr_merged: None,
            origin: None,
            issue: None,
            exit_code: None,
            inbox: None,
        }
    }

    fn admission_rule(id: &str) -> crate::automation::AutomationRule {
        crate::automation::AutomationRule {
            id: id.into(),
            enabled: true,
            event: crate::automation::AutomationEventKind::Notification,
            predicate: crate::automation::AutomationPredicate::default(),
            action: crate::automation::ActionTemplate {
                cap: "notify.push".into(),
                params: BTreeMap::from([("body".into(), "{message}".into())]),
            },
            debounce_secs: 0,
            idle_secs: None,
            once_per_key: false,
            max_per_hour: 30,
            max_action_per_hour: 30,
            schedule: None,
            autonomy: crate::automation_autonomy::Autonomy::Review,
        }
    }

    fn race_admissions(
        rules: Vec<crate::automation::AutomationRule>,
        left: crate::automation::AutomationEvent,
        right: crate::automation::AutomationEvent,
    ) -> (usize, Vec<AutomationRunRow>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        drop(Db::open_at(&path).unwrap());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let handles: Vec<_> = [left, right]
            .into_iter()
            .map(|event| {
                let path = path.clone();
                let barrier = barrier.clone();
                let rules = rules.clone();
                std::thread::spawn(move || {
                    let db = Db::open_at(&path).unwrap();
                    barrier.wait();
                    db.admit_automation_event(&rules, &event, 10_000).unwrap()
                })
            })
            .collect();
        barrier.wait();
        let planned = handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .filter(|admission| matches!(admission, AutomationAdmission::Planned { .. }))
            .count();
        let rows = Db::open_at(&path)
            .unwrap()
            .automation_runs(None, 20)
            .unwrap();
        (planned, rows)
    }

    #[test]
    fn autopilot_terminal_tokens_match_is_terminal() {
        use crate::autopilot::AutopilotState as S;
        let terminal: Vec<&str> = [
            S::Claimed,
            S::Working,
            S::PrOpened,
            S::Shepherding,
            S::NeedsHuman,
            S::Done,
            S::Stopped,
        ]
        .into_iter()
        .filter(|s| s.is_terminal())
        .map(S::as_str)
        .collect();
        assert_eq!(terminal, super::AUTOPILOT_TERMINAL_STATES);
    }

    #[test]
    fn budget_usage_active_lanes_counts_an_active_autopilot_run() {
        use crate::autopilot::{AutopilotIssueKey, AutopilotState};
        use crate::store::{AutopilotStore, ClaimOutcome};
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let claim = |issue: &str| match db
            .claim_autopilot_slots(
                &AutopilotIssueKey::new("linear", "work", issue),
                "/repo",
                9,
                1,
                true,
                now_ms / 1000,
            )
            .unwrap()
        {
            ClaimOutcome::Claimed(run) => run.id,
            other => panic!("{other:?}"),
        };
        let live = claim("THE-1");
        let finished = claim("THE-2");
        assert_eq!(db.automation_budget_usage(now_ms).unwrap().active_lanes, 2);
        // A terminal run frees its lane.
        assert!(
            db.transition_autopilot(
                finished,
                AutopilotState::Claimed,
                AutopilotState::Stopped,
                Some("stopped"),
                None,
                now_ms / 1000
            )
            .unwrap()
        );
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.active_lanes, 1, "only run {live} is active");
        // Neither claim is a spawn row; the pickup's own audit row is.
        assert_eq!(usage.spawns_24h, 0);
    }

    #[test]
    fn budget_usage_counts_lead_manual_opens_and_autopilot_pickups() {
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let now = now_ms / 1000;
        let mut lead = run("lead:manual", "session:s1", now - 60);
        lead.trigger_kind = "lead".into();
        lead.action_cap = "sessions.open".into();
        lead.autonomy = Some("review".into());
        let id = db.start_automation_run(&lead).unwrap();
        db.finish_automation_run(id, "succeeded", None, None, now)
            .unwrap();
        assert_eq!(db.automation_budget_usage(now_ms).unwrap().spawns_24h, 1);
        // An in-flight autopilot pickup holds a spawn and a lane; a pickup
        // whose claim lost (`skipped`) holds neither.
        let mut pickup = run("autopilot:repo", "issue:linear:work:THE-1", now - 30);
        pickup.trigger_kind = "issue_matched".into();
        pickup.action_cap = "autopilot.run".into();
        pickup.autonomy = Some("review".into());
        db.start_automation_run(&pickup).unwrap();
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.spawns_24h, 2);
        assert_eq!(usage.active_lanes, 1);
        let mut lost = pickup.clone();
        lost.event_id = "issue:linear:work:THE-2".into();
        let lost_id = db.start_automation_run(&lost).unwrap();
        db.finish_automation_run(lost_id, "skipped", Some("claim lost"), None, now)
            .unwrap();
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.spawns_24h, 2);
        assert_eq!(usage.active_lanes, 1);
    }

    #[test]
    fn budget_usage_counts_an_in_flight_lead_agents_run() {
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let now = now_ms / 1000;
        let mut lane = run("lead:agents.run", "lead-run:linear:THE-1", now - 5);
        lane.trigger_kind = "lead".into();
        lane.action_cap = "agents.run".into();
        lane.autonomy = Some("review".into());
        let id = db.start_automation_run(&lane).unwrap();
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!((usage.active_lanes, usage.spawns_24h), (1, 1));
        // Finished: the dispatch row holds the lane from here on, and the
        // spawn still counts for the day.
        db.finish_automation_run(id, "succeeded", None, None, now)
            .unwrap();
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!((usage.active_lanes, usage.spawns_24h), (0, 1));
    }

    #[test]
    fn budget_usage_exempts_only_a_proposed_pipeline_start() {
        // `propose` gates `pipeline.start` alone; `autopilot.run`,
        // `sessions.open` and `lead.wake` run regardless, so their `propose`
        // rows must still hold spawns (and an in-flight pickup a lane).
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let now = now_ms / 1000;
        let mut pickup = run("auto", "pickup", now - 30);
        pickup.action_cap = "autopilot.run".into();
        pickup.autonomy = Some("propose".into());
        db.start_automation_run(&pickup).unwrap();
        for cap in ["sessions.open", "lead.wake"] {
            let mut r = run("auto", &format!("done-{cap}"), now - 60);
            r.action_cap = cap.into();
            r.autonomy = Some("propose".into());
            let id = db.start_automation_run(&r).unwrap();
            db.finish_automation_run(id, "succeeded", None, None, now)
                .unwrap();
        }
        let mut proposed = run("auto", "proposed-start", now - 30);
        proposed.action_cap = "pipeline.start".into();
        proposed.autonomy = Some("propose".into());
        db.start_automation_run(&proposed).unwrap();
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.active_lanes, 1, "the in-flight autopilot pickup");
        assert_eq!(usage.spawns_24h, 3, "all but the proposed pipeline.start");
    }

    fn budget_dispatch(
        db: &Db,
        issue: &str,
        status: &str,
        rule: Option<&str>,
        parent: Option<i64>,
        at_ms: i64,
    ) -> i64 {
        use crate::store::NotificationStore;
        let id = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                issue_id: issue,
                worktree_path: "/wt/budget",
                agent_name: "codex",
                stage: None,
                parent_id: None,
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status=?1, automation_rule=?2, parent_id=?3, \
                 dispatched_at_ms=?4 WHERE id=?5",
                params![status, rule, parent, at_ms, id],
            )
            .unwrap();
        id
    }

    #[test]
    fn budget_usage_counts_active_lanes_and_day_spawns() {
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let now = now_ms / 1000;
        assert_eq!(
            db.automation_budget_usage(now_ms).unwrap(),
            crate::automation_budget::BudgetUsage::default()
        );
        // Lanes: two rows of THE-1 count once, a manual row counts and a done
        // row does not.
        let root = budget_dispatch(
            &db,
            "THE-1",
            "running",
            Some("r"),
            None,
            now_ms - 5 * 86_400_000,
        );
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET session_id='auto-1' WHERE id=?1",
                params![root],
            )
            .unwrap();
        budget_dispatch(
            &db,
            "THE-1",
            "waiting_human",
            Some("r"),
            Some(root),
            now_ms - 1_000,
        );
        let second = budget_dispatch(
            &db,
            "THE-2",
            "queued",
            Some("r"),
            None,
            now_ms - 3 * 86_400_000,
        );
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET session_id='auto-2' WHERE id=?1",
                params![second],
            )
            .unwrap();
        let manual = budget_dispatch(&db, "THE-3", "running", None, None, now_ms);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET session_id='manual-1' WHERE id=?1",
                params![manual],
            )
            .unwrap();
        budget_dispatch(&db, "THE-4", "done", Some("r"), Some(root), now_ms - 2_000);
        // Runs: succeeded, failed and timed-out spawns in the window count
        // (a failed or timed-out spawn may still have started a session);
        // propose, other caps and old runs do not.
        let mut counted = 0;
        for (cap, outcome, autonomy, at, counts) in [
            (
                "pipeline.start",
                "succeeded",
                Some("review"),
                now - 60,
                true,
            ),
            ("sessions.open", "succeeded", None, now - 60, true),
            ("lead.wake", "succeeded", None, now - 86_400, true),
            (
                "pipeline.start",
                "succeeded",
                Some("propose"),
                now - 60,
                false,
            ),
            ("pipeline.start", "failed", Some("review"), now - 60, true),
            // Only pipeline.start is free at propose: a session cap spawns.
            (
                "sessions.open",
                "succeeded",
                Some("propose"),
                now - 60,
                true,
            ),
            ("sessions.open", "timed_out", None, now - 60, true),
            ("notify.push", "succeeded", None, now - 60, false),
            ("sessions.open", "succeeded", None, now - 86_401, false),
        ] {
            let mut r = run("r", &format!("e{at}{cap}{outcome}"), at);
            r.action_cap = cap.into();
            r.autonomy = autonomy.map(str::to_string);
            let id = db.start_automation_run(&r).unwrap();
            db.finish_automation_run(id, outcome, None, None, at)
                .unwrap();
            counted += usize::from(counts);
        }
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.active_lanes, 3, "THE-1, THE-2 and the manual THE-3");
        assert_eq!(usage.all_lanes, 3, "THE-1, THE-2 and the manual THE-3");
        // The two parent-linked advances inside 24 h are not spawns.
        assert_eq!(counted, 6);
        assert_eq!(usage.spawns_24h, 6);
    }

    /// One lane draws one spawn, however many later stages it runs.
    #[test]
    fn budget_usage_does_not_count_stage_advances_as_spawns() {
        use crate::automation_budget::{Budgets, SpawnKind, check};
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let now = now_ms / 1000;
        let mut start = run("r", "lane-start", now - 120);
        start.action_cap = "pipeline.start".into();
        start.autonomy = Some("review".into());
        let id = db.start_automation_run(&start).unwrap();
        db.finish_automation_run(id, "succeeded", None, None, now - 110)
            .unwrap();
        let at = now_ms - 1_000;
        let coder = budget_dispatch(&db, "THE-1", "done", Some("r"), None, at);
        let review = budget_dispatch(&db, "THE-1", "done", Some("r"), Some(coder), at);
        budget_dispatch(&db, "THE-1", "running", Some("r"), Some(review), at);
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.active_lanes, 1);
        assert_eq!(usage.spawns_24h, 1, "only the lane's start");
        // With the day's spawns used up the lane still advances, while a new
        // lane is refused naming the key.
        let one_a_day = Budgets {
            max_concurrent_lanes: 2,
            max_spawns_per_day: 1,
        };
        assert_eq!(check(&one_a_day, &usage, SpawnKind::NextStage), Ok(()));
        let refusal = check(&one_a_day, &usage, SpawnKind::NewLane)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("[automations] max_spawns_per_day"),
            "{refusal}"
        );
    }

    #[test]
    fn budget_usage_counts_in_flight_runs() {
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let now = now_ms / 1000;
        // Autopilot starts work even at propose; pipeline.start at propose
        // only raises an approval. Both other actions hold a spawn and the
        // review pipeline also holds a lane slot.
        for (cap, autonomy, suffix) in [
            ("pipeline.start", Some("review"), "pipeline-review"),
            ("pipeline.start", Some("propose"), "pipeline-propose"),
            ("autopilot.run", Some("propose"), "autopilot-propose"),
            ("sessions.open", None, "session"),
        ] {
            let mut r = run("r", &format!("inflight-{suffix}"), now - 30);
            r.action_cap = cap.into();
            r.autonomy = autonomy.map(str::to_string);
            db.start_automation_run(&r).unwrap();
        }
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.active_lanes, 2, "both in-flight lanes");
        assert_eq!(usage.all_lanes, 0, "no dispatch row yet");
        assert_eq!(usage.spawns_24h, 3, "pipeline, autopilot and session runs");
    }

    #[test]
    fn budget_usage_keeps_manual_sessions_visible_beside_reservations() {
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let now = now_ms / 1000;
        let manual = budget_dispatch(&db, "THE-88", "running", None, None, now_ms);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET session_id='manual-session' WHERE id=?1",
                params![manual],
            )
            .unwrap();
        let mut reservation = run("r", "inflight-with-manual", now - 30);
        reservation.action_cap = "pipeline.start".into();
        reservation.autonomy = Some("review".into());
        db.start_automation_run(&reservation).unwrap();

        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.active_lanes, 2, "reservation and manual session");
        assert_eq!(usage.all_lanes, 1, "manual session stays visible");
    }

    /// Lane counts `(active_lanes, all_lanes)` of a DB holding one row.
    fn lanes_of_one_row(status: &str, rule: Option<&str>, stamps: &str) -> (u32, u32) {
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let id = budget_dispatch(&db, "THE-9", status, rule, None, now_ms - 1_000);
        db.conn()
            .execute(
                &format!("UPDATE agent_dispatches SET {stamps} WHERE id=?1"),
                params![id],
            )
            .unwrap();
        let usage = db.automation_budget_usage(now_ms).unwrap();
        (usage.active_lanes, usage.all_lanes)
    }

    /// Regression (THE-4047): a row left by a dead daemon held a slot after it
    /// was marked done, because its session never got an exit stamp.
    #[test]
    fn budget_usage_ignores_done_row_with_unstamped_session() {
        for status in ["done", "abandoned"] {
            assert_eq!(
                lanes_of_one_row(status, Some("r"), "session_id='s1'"),
                (0, 0),
                "{status}"
            );
        }
    }

    #[test]
    fn budget_usage_counts_agent_run_row_as_a_lane() {
        assert_eq!(lanes_of_one_row("running", None, "session_id='s2'"), (1, 1));
        // A reservation holds its lane before the session is bound; a row that
        // is only recorded does not.
        assert_eq!(
            lanes_of_one_row("spawning", None, "session_id=NULL"),
            (1, 0)
        );
        assert_eq!(lanes_of_one_row("queued", None, "session_id=NULL"), (0, 0));
    }

    /// An autopilot worker's dispatch row and its run are one lane.
    #[test]
    fn budget_usage_counts_an_autopilot_worker_once() {
        let db = Db::open_memory().unwrap();
        let row = budget_dispatch(&db, "THE-1", "running", None, None, 1_000);
        db.conn()
            .execute(
                "INSERT INTO autopilot_runs(provider,account,issue_id,repo_root,state,\
                 dispatch_id,created_at,updated_at) \
                 VALUES('linear','work','THE-1','/repo','working',?1,1,1)",
                params![row],
            )
            .unwrap();
        assert_eq!(db.automation_budget_usage(10_000).unwrap().active_lanes, 1);
    }

    #[test]
    fn dispatch_continues_lane_needs_an_earlier_session_of_the_same_issue() {
        let db = Db::open_memory().unwrap();
        let set = |id: i64, stamps: &str| {
            db.conn()
                .execute(
                    &format!("UPDATE agent_dispatches SET {stamps} WHERE id=?1"),
                    params![id],
                )
                .unwrap();
        };
        let coder = budget_dispatch(&db, "THE-1", "queued", None, None, 1_000);
        assert!(!db.dispatch_continues_lane(coder).unwrap(), "first open");
        // A recorded parent that never ran proves nothing.
        let review = budget_dispatch(&db, "THE-1", "queued", None, Some(coder), 1_000);
        assert!(!db.dispatch_continues_lane(review).unwrap());
        set(coder, "session_id='s1', status='done'");
        assert!(db.dispatch_continues_lane(review).unwrap());
        // Another worktree is the same lane only through its parent.
        set(review, "worktree_path='/wt/other'");
        assert!(db.dispatch_continues_lane(review).unwrap());
        set(review, "parent_id=NULL");
        assert!(!db.dispatch_continues_lane(review).unwrap());
        // Naming another issue's row as parent buys nothing.
        let other = budget_dispatch(&db, "THE-2", "queued", None, Some(coder), 1_000);
        assert!(!db.dispatch_continues_lane(other).unwrap());
        assert!(!db.dispatch_continues_lane(9_999).unwrap());
    }

    #[test]
    fn budget_usage_counts_each_occupied_session_and_ignores_missing_ids() {
        let db = Db::open_memory().unwrap();
        for (rule, session) in [
            (Some("r"), Some("session-a")),
            (Some("r"), Some("session-b")),
            (None, None),
            (None, Some("")),
        ] {
            let id = budget_dispatch(&db, "THE-77", "running", rule, None, 10_000);
            db.conn()
                .execute(
                    "UPDATE agent_dispatches SET session_id=?1 WHERE id=?2",
                    params![session, id],
                )
                .unwrap();
        }
        let usage = db.automation_budget_usage(10_000).unwrap();
        assert_eq!(usage.active_lanes, 1, "admission still deduplicates issues");
        assert_eq!(usage.all_lanes, 2, "two occupied sessions on one issue");
    }

    #[test]
    fn budget_usage_does_not_count_parked_rows() {
        for status in ["waiting_human", "pr_open"] {
            assert_eq!(
                lanes_of_one_row(status, Some("r"), "session_id='s3'"),
                (0, 0),
                "{status}"
            );
        }
    }

    #[test]
    fn budget_usage_frees_a_positively_exited_running_row() {
        assert_eq!(
            lanes_of_one_row("running", Some("r"), "session_id='s4'"),
            (1, 1)
        );
        for stamp in ["exited_at_ms=5", "exit_code=0"] {
            assert_eq!(
                lanes_of_one_row("running", Some("r"), &format!("session_id='s4', {stamp}")),
                (0, 0),
                "{stamp}"
            );
        }
    }

    const ALL_DISPATCH_STATUSES: [crate::issue::AgentDispatchStatus; 13] = {
        use crate::issue::AgentDispatchStatus as S;
        [
            S::Queued,
            S::Spawning,
            S::Running,
            S::WaitingHuman,
            S::PrOpen,
            S::Merged,
            S::Landed,
            S::Superseded,
            S::Abandoned,
            S::Keep,
            S::Done,
            S::Failed,
            S::Unknown,
        ]
    };

    #[test]
    fn slot_dispatch_tokens_match_holds_slot() {
        let slots: Vec<&str> = ALL_DISPATCH_STATUSES
            .into_iter()
            .filter(|s| s.holds_slot())
            .map(|s| s.as_str())
            .collect();
        assert_eq!(slots, super::SLOT_DISPATCH_TOKENS);
    }

    #[test]
    fn occupancy_sql_matches_occupies_lane() {
        use crate::store::NotificationStore;
        let db = Db::open_memory().unwrap();
        let mut occupied = 0;
        for status in ALL_DISPATCH_STATUSES {
            for stamp in ["exit_code=NULL", "exit_code=0", "exited_at_ms=5"] {
                let issue = format!("{}-{stamp}", status.as_str());
                let id = budget_dispatch(&db, &issue, status.as_str(), None, None, 1_000);
                db.conn()
                    .execute(
                        &format!(
                            "UPDATE agent_dispatches SET {stamp}, \
                             session_id='test-session' WHERE id=?1"
                        ),
                        params![id],
                    )
                    .unwrap();
                let in_sql: bool = db
                    .conn()
                    .query_row(
                        &format!(
                            "SELECT COUNT(*) FROM agent_dispatches WHERE id=?1 AND {}",
                            super::occupied_dispatch_sql()
                        ),
                        params![id],
                        |row| row.get(0),
                    )
                    .unwrap();
                let row = db.get_dispatch(id).unwrap().unwrap();
                assert_eq!(in_sql, row.occupies_lane(), "{issue}");
                occupied += u32::from(in_sql);
            }
        }
        // The meter and admission read the same rule through one function.
        assert_eq!(occupied, 3);
        assert_eq!(
            db.automation_budget_usage(10_000).unwrap().all_lanes,
            occupied
        );
    }

    #[test]
    fn budget_usage_frees_a_crash_orphaned_lane_after_the_in_flight_window() {
        let db = Db::open_memory().unwrap();
        let now_ms: i64 = 10 * 86_400_000;
        let now = now_ms / 1000;
        // A `pipeline.start` left `started` by a crash six hours ago is an
        // orphan: it no longer holds a lane, but still counts as a spawn.
        let mut orphan = run("r", "orphan", now - IN_FLIGHT_WINDOW_SECS);
        orphan.action_cap = "pipeline.start".into();
        orphan.autonomy = Some("review".into());
        db.start_automation_run(&orphan).unwrap();
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.active_lanes, 0, "orphan must not hold a lane");
        assert_eq!(usage.spawns_24h, 1, "orphan still counts as a spawn");
        // One second younger is still a live in-flight lane.
        let mut live = orphan.clone();
        live.event_id = "live".into();
        live.action_cap = "autopilot.run".into();
        live.started_at = now - IN_FLIGHT_WINDOW_SECS + 1;
        db.start_automation_run(&live).unwrap();
        let usage = db.automation_budget_usage(now_ms).unwrap();
        assert_eq!(usage.active_lanes, 1);
        assert_eq!(usage.spawns_24h, 2);
    }

    #[test]
    fn one_unreadable_ledger_fails_only_its_own_rule() {
        let db = Db::open_memory().unwrap();
        let rules = vec![admission_rule("bad"), admission_rule("good")];
        // Seed both ledgers, then corrupt one by hand.
        let admitted = db
            .admit_automation_event(&rules, &admission_event("e0", "k0", None), 9_000)
            .unwrap();
        assert_eq!(admitted.len(), 2);
        db.conn()
            .execute(
                "UPDATE automation_state SET recent_fires_json='not json' WHERE rule_id='bad'",
                [],
            )
            .unwrap();
        let admitted = db
            .admit_automation_event(&rules, &admission_event("e1", "k1", None), 10_000)
            .unwrap();
        assert_eq!(admitted.len(), 2, "{admitted:?}");
        let good = &db.automation_runs(Some("good"), 1).unwrap()[0];
        assert_eq!(
            (good.event_id.as_str(), good.outcome.as_str()),
            ("e1", "started")
        );
        let bad = &db.automation_runs(Some("bad"), 1).unwrap()[0];
        assert_eq!(
            (bad.event_id.as_str(), bad.outcome.as_str()),
            ("e1", "failed")
        );
        assert!(
            bad.error
                .as_deref()
                .is_some_and(|e| e.contains("recent_fires_json")),
            "{bad:?}"
        );
        assert_eq!(bad.finished_at, Some(10_000));
        // The corrupt row is left for the operator, not overwritten.
        let raw: String = db
            .conn()
            .query_row(
                "SELECT recent_fires_json FROM automation_state WHERE rule_id='bad'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw, "not json");
        // A rule the event does not target gets no audit row.
        db.admit_automation_event(&rules, &admission_event("e2", "k2", Some("good")), 10_001)
            .unwrap();
        assert_eq!(
            db.automation_runs(Some("bad"), 1).unwrap()[0].event_id,
            "e1"
        );
        // The paused path also survives the corrupt row.
        let written = db
            .audit_paused_automation_event(&rules, &admission_event("e3", "k3", None), 10_002)
            .unwrap();
        assert_eq!(written, 2);
        // A column of the wrong type is set aside the same way.
        db.conn()
            .execute(
                "UPDATE automation_state SET recent_fires_json='[]', once_keys_json=X'FF' \
                 WHERE rule_id='bad'",
                [],
            )
            .unwrap();
        let admitted = db
            .admit_automation_event(&rules, &admission_event("e4", "k4", None), 20_000)
            .unwrap();
        assert_eq!(admitted.len(), 2);
        assert_eq!(
            db.automation_runs(Some("bad"), 1).unwrap()[0].outcome,
            "failed"
        );
    }

    #[test]
    fn unreadable_once_keys_keep_valid_action_rate_history() {
        let db = Db::open_memory().unwrap();
        let mut bad = admission_rule("bad");
        bad.max_action_per_hour = 1;
        let mut limited = admission_rule("limited");
        limited.max_action_per_hour = 1;
        let mut available = admission_rule("available");
        available.action.cap = "merge.add".into();
        available.max_action_per_hour = 1;
        db.put_automation_state(&AutomationStateRow {
            rule_id: bad.id.clone(),
            action_fires: BTreeMap::from([("notify.push".into(), vec![9_999])]),
            updated_at: 9_999,
            ..Default::default()
        })
        .unwrap();
        db.put_automation_state(&AutomationStateRow {
            rule_id: limited.id.clone(),
            updated_at: 9_999,
            ..Default::default()
        })
        .unwrap();
        db.put_automation_state(&AutomationStateRow {
            rule_id: available.id.clone(),
            updated_at: 9_999,
            ..Default::default()
        })
        .unwrap();
        db.conn()
            .execute(
                "UPDATE automation_state SET once_keys_json='not json' WHERE rule_id='bad'",
                [],
            )
            .unwrap();

        let admitted = db
            .admit_automation_event(
                &[bad, limited, available],
                &admission_event("e1", "k1", None),
                10_000,
            )
            .unwrap();
        assert_eq!(admitted.len(), 3);
        assert_eq!(
            db.automation_runs(Some("bad"), 1).unwrap()[0].outcome,
            "failed"
        );
        assert_eq!(
            db.automation_runs(Some("limited"), 1).unwrap()[0]
                .skip_reason
                .as_deref(),
            Some("actionratelimited")
        );
        assert_eq!(
            db.automation_runs(Some("available"), 1).unwrap()[0].outcome,
            "started"
        );
    }

    #[test]
    fn prune_keeps_spawn_rows_inside_the_budget_window_and_in_flight_runs() {
        let db = Db::open_memory().unwrap();
        let now = crate::util::now();
        // Recent spawn rows: never pruned even past the retention count.
        for n in 0..3 {
            let mut r = run("spawner", &format!("recent{n}"), now - 60 + n);
            r.action_cap = "pipeline.start".into();
            r.autonomy = Some("review".into());
            let id = db.start_automation_run(&r).unwrap();
            db.finish_automation_run(id, "succeeded", None, None, now)
                .unwrap();
        }
        // An old in-flight row is kept too.
        let mut old_started = run("spawner", "old-started", now - 3 * 86_400);
        old_started.action_cap = "notify.push".into();
        db.start_automation_run(&old_started).unwrap();
        // An old finished spawn row outside the window may go.
        let mut old = run("spawner", "old", now - 2 * 86_400);
        old.action_cap = "pipeline.start".into();
        let id = db.start_automation_run(&old).unwrap();
        db.finish_automation_run(id, "succeeded", None, None, now - 2 * 86_400)
            .unwrap();
        assert_eq!(db.prune_automation_runs(1).unwrap(), 1);
        let left: Vec<String> = db
            .automation_runs(Some("spawner"), 99)
            .unwrap()
            .into_iter()
            .map(|row| row.event_id)
            .collect();
        assert_eq!(left.len(), 4, "{left:?}");
        assert!(!left.iter().any(|e| e == "old"), "{left:?}");
    }

    #[test]
    fn prune_drops_non_spawn_rows_from_the_budget_window() {
        let db = Db::open_memory().unwrap();
        let now = crate::util::now();
        let mut skipped = run("r", "skipped", now - 120);
        skipped.action_cap = "pipeline.start".into();
        let id = db.start_automation_run(&skipped).unwrap();
        db.finish_automation_run(id, "skipped", Some("debounced"), None, now - 120)
            .unwrap();
        let mut proposed = run("r", "proposed", now - 110);
        proposed.action_cap = "pipeline.start".into();
        proposed.autonomy = Some("propose".into());
        let id = db.start_automation_run(&proposed).unwrap();
        db.finish_automation_run(id, "succeeded", None, None, now - 110)
            .unwrap();
        let mut spawned = run("r", "spawned", now - 100);
        spawned.action_cap = "pipeline.start".into();
        spawned.autonomy = Some("review".into());
        let id = db.start_automation_run(&spawned).unwrap();
        db.finish_automation_run(id, "succeeded", None, None, now - 100)
            .unwrap();
        let newest = db
            .start_automation_run(&run("r", "newest", now - 10))
            .unwrap();
        db.finish_automation_run(newest, "succeeded", None, None, now - 10)
            .unwrap();

        assert_eq!(db.prune_automation_runs(1).unwrap(), 2);
        let left: Vec<String> = db
            .automation_runs(Some("r"), 99)
            .unwrap()
            .into_iter()
            .map(|row| row.event_id)
            .collect();
        assert_eq!(left, ["newest", "spawned"]);
    }

    fn run(rule: &str, event: &str, at: i64) -> NewAutomationRun {
        NewAutomationRun {
            rule_id: rule.into(),
            event_id: event.into(),
            event_key: format!("key:{event}"),
            trigger_kind: "notification".into(),
            event_summary: "bounded event".into(),
            action_cap: "notify.push".into(),
            action_summary: "bounded action".into(),
            started_at: at,
            autonomy: None,
        }
    }

    #[test]
    fn automation_state_roundtrips() {
        let db = Db::open_memory().unwrap();
        let state = AutomationStateRow {
            rule_id: "r1".into(),
            enabled_override: Some(false),
            last_fired_at: Some(99),
            recent_fires: vec![1, 99],
            action_fires: BTreeMap::from([("notify.push".into(), vec![99])]),
            once_keys: vec![EventKey("k2".into()), EventKey("k1".into())],
            updated_at: 100,
        };
        db.put_automation_state(&state).unwrap();
        assert_eq!(db.automation_state("r1").unwrap(), Some(state));
        assert_eq!(db.automation_state("missing").unwrap(), None);
    }

    #[test]
    fn audit_start_finish_filter_and_retention_are_bounded() {
        let db = Db::open_memory().unwrap();
        for (rule, event, at) in [
            ("r1", "e1", 1),
            ("r1", "e2", 2),
            ("r1", "e3", 3),
            ("r2", "e4", 4),
        ] {
            let id = db.start_automation_run(&run(rule, event, at)).unwrap();
            db.finish_automation_run(id, "succeeded", None, None, at + 1)
                .unwrap();
        }
        let r1 = db.automation_runs(Some("r1"), 99).unwrap();
        assert_eq!(
            r1.iter()
                .map(|row| row.event_id.as_str())
                .collect::<Vec<_>>(),
            ["e3", "e2", "e1"]
        );
        assert!(r1.iter().all(|row| row.outcome == "succeeded"));

        assert_eq!(db.prune_automation_runs(2).unwrap(), 1);
        assert_eq!(db.automation_runs(Some("r1"), 99).unwrap().len(), 2);
        assert_eq!(db.automation_runs(Some("r2"), 99).unwrap().len(), 1);
    }

    /// Most events match no rule. Admitting one writes nothing, so it must
    /// not queue behind (or block) another writer for the write lock.
    #[test]
    fn an_event_matching_no_rule_admits_without_the_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        let writer = Db::open_at(&path).unwrap();
        let db = Db::open_at_with_busy_timeout(&path, std::time::Duration::ZERO).unwrap();
        let rules = [admission_rule("r1")];
        let unmatched = admission_event("e1", "k1", Some("some-other-rule"));
        let matched = admission_event("e2", "k2", None);

        writer.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(
            db.admit_automation_event(&rules, &unmatched, 10_000)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.audit_paused_automation_event(&rules, &unmatched, 10_000)
                .unwrap(),
            0
        );
        // A matching event still needs the lock, and fails while it is held.
        assert!(db.admit_automation_event(&rules, &matched, 10_000).is_err());
        writer.conn().execute_batch("ROLLBACK").unwrap();

        let admitted = db.admit_automation_event(&rules, &matched, 10_000).unwrap();
        assert!(matches!(
            admitted.as_slice(),
            [AutomationAdmission::Planned { .. }]
        ));
        assert_eq!(db.automation_runs(None, 10).unwrap().len(), 1);
    }

    /// Skipped audits for an event no rule matches must not read any rule's
    /// ledger. Deny reads of `automation_state` so a read fails loudly.
    #[test]
    fn unmatched_skipped_audit_does_not_read_automation_state() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let mut db = Db::open_memory().unwrap();
        let rules = [admission_rule("r1")];
        db.put_automation_state(&AutomationStateRow {
            rule_id: "r1".into(),
            updated_at: 7,
            ..Default::default()
        })
        .unwrap();
        let unmatched = admission_event("e1", "k1", Some("some-other-rule"));
        let matched = admission_event("e2", "k2", None);
        db.conn_mut()
            .authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read {
                    table_name: "automation_state",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
        assert!(
            db.admit_automation_event(&rules, &unmatched, 10_000)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.audit_paused_automation_event(&rules, &unmatched, 10_000)
                .unwrap(),
            0
        );
        assert!(db.automation_runs(None, 10).unwrap().is_empty());
        // Matching audits still read the ledger (denied here), and still
        // evaluate and write once the read is allowed again.
        assert!(
            db.audit_paused_automation_event(&rules, &matched, 10_000)
                .is_err()
        );
        db.conn_mut()
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        assert_eq!(
            db.audit_paused_automation_event(&rules, &matched, 10_001)
                .unwrap(),
            1
        );
        let rows = db.automation_runs(Some("r1"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event_id, "e2");
        assert_eq!(rows[0].outcome, "skipped");
        assert_eq!(rows[0].skip_reason.as_deref(), Some("paused"));
        assert_eq!(db.automation_state("r1").unwrap().unwrap().updated_at, 7);
    }

    /// Pruning runs after every admitted event and every finished run, so a
    /// pass with nothing to delete must cost about one walk of the audit
    /// index, not a count of the newer rows for every stored row.
    #[test]
    fn prune_with_nothing_to_delete_walks_the_audit_log_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        const RULES: i64 = 20;
        const PER_RULE: i64 = 200;
        const OPS_PER_TICK: usize = 100;
        let mut db = Db::open_memory().unwrap();
        db.conn().execute_batch("BEGIN").unwrap();
        for rule in 0..RULES {
            for n in 0..PER_RULE {
                let id = db
                    .start_automation_run(&run(&format!("r{rule}"), &format!("e{rule}-{n}"), n))
                    .unwrap();
                db.finish_automation_run(id, "succeeded", None, None, n + 1)
                    .unwrap();
            }
        }
        db.conn().execute_batch("COMMIT").unwrap();

        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ticks);
        db.conn_mut()
            .progress_handler(
                OPS_PER_TICK as std::ffi::c_int,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        assert_eq!(db.prune_automation_runs(PER_RULE as usize).unwrap(), 0);
        db.conn_mut()
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        let ops = ticks.load(Ordering::Relaxed) * OPS_PER_TICK;
        let rows = (RULES * PER_RULE) as usize;
        // A single index walk is a handful of VM steps per row; the old
        // per-row count of newer rows cost hundreds.
        assert!(ops < rows * 40, "{ops} VM steps for {rows} rows");

        // The same store still prunes once a rule goes over its retention.
        let id = db
            .start_automation_run(&run("r3", "over", PER_RULE))
            .unwrap();
        db.finish_automation_run(id, "succeeded", None, None, PER_RULE + 1)
            .unwrap();
        assert_eq!(db.prune_automation_runs(PER_RULE as usize).unwrap(), 1);
        let left = db.automation_runs(Some("r3"), 999).unwrap();
        assert_eq!(left.len(), PER_RULE as usize);
        assert_eq!(left[0].event_id, "over");
        assert!(left.iter().all(|row| row.event_id != "e3-0"));
    }

    /// Rows that share a `started_at` are ordered by id, so retention keeps
    /// the newest ids and never deletes more than the overflow.
    #[test]
    fn prune_breaks_started_at_ties_by_id_per_rule() {
        let db = Db::open_memory().unwrap();
        for (rule, event) in [
            ("r1", "a"),
            ("r2", "x"),
            ("r1", "b"),
            ("r1", "c"),
            ("r2", "y"),
        ] {
            let id = db.start_automation_run(&run(rule, event, 7)).unwrap();
            db.finish_automation_run(id, "succeeded", None, None, 8)
                .unwrap();
        }
        assert_eq!(db.prune_automation_runs(2).unwrap(), 1);
        let events = |rule: &str| -> Vec<String> {
            db.automation_runs(Some(rule), 99)
                .unwrap()
                .into_iter()
                .map(|row| row.event_id)
                .collect()
        };
        assert_eq!(events("r1"), ["c", "b"]);
        assert_eq!(events("r2"), ["y", "x"]);
        assert_eq!(db.prune_automation_runs(2).unwrap(), 0);
    }

    /// All rules over retention are cleaned up atomically: a SQL error on a
    /// later rule's delete rolls back the earlier rules' deletes.
    #[test]
    fn prune_rolls_back_earlier_rules_when_a_later_delete_aborts() {
        let db = Db::open_memory().unwrap();
        for rule in ["r1", "r2"] {
            for n in 0..2 {
                let id = db
                    .start_automation_run(&run(rule, &format!("{rule}-{n}"), n))
                    .unwrap();
                db.finish_automation_run(id, "succeeded", None, None, n + 1)
                    .unwrap();
            }
        }
        // Abort on the second row deleted, so the first rule's one overflow
        // row is already deleted when the trigger fires.
        db.conn()
            .execute_batch(
                "CREATE TABLE prune_probe (deleted INTEGER NOT NULL); \
                 INSERT INTO prune_probe VALUES (0); \
                 CREATE TRIGGER prune_abort_second BEFORE DELETE ON automation_runs \
                 BEGIN \
                   UPDATE prune_probe SET deleted = deleted + 1; \
                   SELECT RAISE(ABORT, 'abort prune') \
                     WHERE (SELECT deleted FROM prune_probe) > 1; \
                 END;",
            )
            .unwrap();
        assert!(db.prune_automation_runs(1).is_err());
        for rule in ["r1", "r2"] {
            assert_eq!(
                db.automation_runs(Some(rule), 99).unwrap().len(),
                2,
                "{rule}"
            );
        }
    }

    /// A retain-3 prune that waits behind a retain-1 prune must calculate its
    /// cutoff after that prune commits, not delete a just-finished row against
    /// a stale cutoff.
    #[test]
    fn competing_prune_keeps_started_row_against_a_stale_cutoff() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.start_automation_run(&run("r", "e1", 1)).unwrap();
            for n in 2..=5 {
                let id = db
                    .start_automation_run(&run("r", &format!("e{n}"), n))
                    .unwrap();
                db.finish_automation_run(id, "succeeded", None, None, n + 1)
                    .unwrap();
            }
        }
        let writer = Db::open_at(&path).unwrap();
        writer.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        static PRUNE_BUSY_SEEN: AtomicBool = AtomicBool::new(false);
        PRUNE_BUSY_SEEN.store(false, Ordering::Release);
        fn note_prune_busy(_: i32) -> bool {
            PRUNE_BUSY_SEEN.store(true, Ordering::Release);
            true
        }
        let mut pruner = Db::open_at(&path).unwrap();
        pruner
            .conn_mut()
            .busy_handler(Some(note_prune_busy))
            .unwrap();
        let prune = std::thread::spawn(move || pruner.prune_automation_runs(3));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !PRUNE_BUSY_SEEN.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            PRUNE_BUSY_SEEN.load(Ordering::Acquire),
            "prune never blocked on the competing writer"
        );
        // A retain-1 prune deletes rows 2-4 and keeps the started row plus
        // row 5; then the started row finishes.
        writer
            .conn()
            .execute(
                "DELETE FROM automation_runs \
                 WHERE rule_id='r' AND outcome <> 'started' AND started_at < 5",
                [],
            )
            .unwrap();
        writer
            .conn()
            .execute(
                "UPDATE automation_runs SET outcome='succeeded', finished_at=6 \
                 WHERE event_id='e1'",
                [],
            )
            .unwrap();
        writer.conn().execute_batch("COMMIT").unwrap();
        assert_eq!(prune.join().unwrap().unwrap(), 0);
        let events: Vec<String> = writer
            .automation_runs(Some("r"), 99)
            .unwrap()
            .into_iter()
            .map(|row| row.event_id)
            .collect();
        assert_eq!(events, ["e5", "e1"]);
    }

    /// THE-3389: Lead runs are read on their own, newest first, so other
    /// rules' runs cannot crowd them out of the Lead bar's window.
    #[test]
    fn lead_automation_runs_selects_lead_rules_and_wakes_only() {
        let db = Db::open_memory().unwrap();
        let mut wake = run("wake-lead", "w", 10);
        wake.action_cap = "lead.wake".into();
        db.start_automation_run(&wake).unwrap();
        db.start_automation_run(&run("lead:triage", "l", 20))
            .unwrap();
        for i in 0..30 {
            db.start_automation_run(&run("spawner", &format!("s{i}"), 100 + i))
                .unwrap();
        }
        // Neither a near-miss prefix nor a LIKE wildcard counts.
        db.start_automation_run(&run("leader:x", "n", 200)).unwrap();
        db.start_automation_run(&run("leadx", "n2", 201)).unwrap();
        // Past the wake's flight window, so the unfinished wake is history only.
        let now = crate::lead_bar::HEADLESS_FLIGHT_SECS + 10_000;
        let rows = db.lead_automation_runs(20, now).unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.rule_id.as_str()).collect();
        assert_eq!(ids, ["lead:triage", "wake-lead"]);
        assert_eq!(db.lead_automation_runs(1, now).unwrap().len(), 1);
    }

    #[test]
    fn audit_failure_fields_roundtrip() {
        let db = Db::open_memory().unwrap();
        let id = db.start_automation_run(&run("r", "e", 10)).unwrap();
        db.finish_automation_run(id, "skipped", Some("debounced"), Some("detail"), 11)
            .unwrap();
        let row = &db.automation_runs(None, 1).unwrap()[0];
        assert_eq!(row.skip_reason.as_deref(), Some("debounced"));
        assert_eq!(row.error.as_deref(), Some("detail"));
        assert_eq!(row.finished_at, Some(11));
    }

    #[test]
    fn admission_records_the_planned_autonomy() {
        let db = Db::open_memory().unwrap();
        let mut rule = admission_rule("auto");
        rule.autonomy = crate::automation_autonomy::Autonomy::Propose;
        let admitted = db
            .admit_automation_event(&[rule], &admission_event("e1", "k", None), 10_000)
            .unwrap();
        assert!(matches!(admitted[0], AutomationAdmission::Planned { .. }));
        let row = &db.automation_runs(Some("auto"), 1).unwrap()[0];
        assert_eq!(row.autonomy.as_deref(), Some("propose"));
    }

    #[test]
    fn paused_audit_skips_every_plan_and_persists_no_state() {
        let db = Db::open_memory().unwrap();
        let mut once = admission_rule("once");
        once.once_per_key = true;
        let rules = vec![admission_rule("plain"), once];
        let written = db
            .audit_paused_automation_event(&rules, &admission_event("e1", "k", None), 10_000)
            .unwrap();
        assert_eq!(written, 2);
        let rows = db.automation_runs(None, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.outcome == "skipped"
            && row.skip_reason.as_deref() == Some("paused")
            && row.finished_at == Some(10_000)));
        // No ledger transition: the once key was never consumed, so a resumed
        // runtime still admits the same event.
        assert_eq!(db.automation_state("once").unwrap(), None);
        let admitted = db
            .admit_automation_event(&rules, &admission_event("e2", "k", None), 10_001)
            .unwrap();
        assert!(
            admitted
                .iter()
                .all(|admission| matches!(admission, AutomationAdmission::Planned { .. }))
        );
    }

    #[test]
    fn run_in_flight_counts_only_recent_unfinished_rows() {
        let db = Db::open_memory().unwrap();
        let now = 100_000;
        assert!(!db.automation_run_in_flight("r", now).unwrap());
        let live = db.start_automation_run(&run("r", "e1", now - 60)).unwrap();
        assert!(db.automation_run_in_flight("r", now).unwrap());
        assert!(!db.automation_run_in_flight("other", now).unwrap());
        db.finish_automation_run(live, "succeeded", None, None, now)
            .unwrap();
        assert!(!db.automation_run_in_flight("r", now).unwrap());
        // An unfinished row older than six hours is a crash orphan.
        db.start_automation_run(&run("r", "e2", now - 6 * 3_600))
            .unwrap();
        assert!(!db.automation_run_in_flight("r", now).unwrap());
        db.start_automation_run(&run("r", "e3", now - 6 * 3_600 + 1))
            .unwrap();
        assert!(db.automation_run_in_flight("r", now).unwrap());
    }

    #[test]
    fn lead_turn_lease_is_exclusive_across_connections_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        let first = Db::open_at(&path).unwrap();
        let second = Db::open_at(&path).unwrap();
        assert!(
            first
                .try_acquire_lead_turn("lead:wake/a", 1, 1_000, 60_000)
                .unwrap()
        );
        assert!(
            !second
                .try_acquire_lead_turn("lead:wake/b", 2, 2_000, 60_000)
                .unwrap()
        );
        assert!(
            !second.release_lead_turn("lead:wake/b", true).unwrap(),
            "a refused turn must not free the holder's slot"
        );
        assert!(
            second.producer_leases().unwrap().is_empty(),
            "the slot is not a headless producer"
        );
        assert!(first.release_lead_turn("lead:wake/a", true).unwrap());
        assert!(
            second
                .try_acquire_lead_turn("lead:wake/b", 2, 3_000, 60_000)
                .unwrap()
        );
    }

    #[test]
    fn lead_turn_lease_expires_and_a_late_release_spares_the_successor() {
        let db = Db::open_memory().unwrap();
        assert!(
            db.try_acquire_lead_turn("lead:wake/a", 1, 1_000, 60_000)
                .unwrap()
        );
        assert!(
            !db.try_acquire_lead_turn("lead:wake/b", 2, 60_999, 60_000)
                .unwrap()
        );
        assert!(
            db.try_acquire_lead_turn("lead:wake/b", 2, 61_000, 60_000)
                .unwrap()
        );
        assert!(!db.release_lead_turn("lead:wake/a", true).unwrap());
        assert!(
            !db.try_acquire_lead_turn("lead:wake/c", 3, 62_000, 60_000)
                .unwrap(),
            "the successor still holds the slot"
        );
    }

    #[test]
    fn lead_turn_lease_reports_held_and_ended_holders() {
        let db = Db::open_memory().unwrap();
        assert_eq!(db.ended_lead_turn_holder(1).unwrap(), None);
        assert!(
            db.try_acquire_lead_turn("lead:wake/a", 1, 1_000, 60_000)
                .unwrap()
        );
        assert!(db.lead_turn_held("lead:wake/a", 60_999).unwrap());
        assert!(!db.lead_turn_held("lead:wake/a", 61_000).unwrap());
        assert!(!db.lead_turn_held("lead:wake/b", 2_000).unwrap());
        assert_eq!(db.ended_lead_turn_holder(60_999).unwrap(), None);
        // A crashed holder: its lease expired, nobody released it.
        assert_eq!(
            db.ended_lead_turn_holder(61_000).unwrap().as_deref(),
            Some("lead:wake/a")
        );
    }

    #[test]
    fn an_unconfirmed_release_keeps_the_holder_for_cleanup() {
        let db = Db::open_memory().unwrap();
        assert!(
            db.try_acquire_lead_turn("lead:wake/a", 1, 1_000, 60_000)
                .unwrap()
        );
        assert!(db.release_lead_turn("lead:wake/a", false).unwrap());
        assert!(!db.lead_turn_held("lead:wake/a", 1_001).unwrap());
        assert_eq!(
            db.ended_lead_turn_holder(1_001).unwrap().as_deref(),
            Some("lead:wake/a"),
            "the next acquirer must still learn whom to clean up after"
        );
        assert!(
            db.try_acquire_lead_turn("lead:wake/b", 2, 1_001, 60_000)
                .unwrap(),
            "the slot itself is free at once"
        );
        assert_eq!(db.ended_lead_turn_holder(1_002).unwrap(), None);
    }

    #[test]
    fn v64_schema_is_additive_and_verified() {
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute_batch(
                "CREATE TABLE existing_cache (id INTEGER PRIMARY KEY, value TEXT NOT NULL); \
             INSERT INTO existing_cache VALUES (1, 'kept');",
            )
            .unwrap();
        crate::db_migrate::migrate_v64(db.conn()).unwrap();
        crate::db_migrate::verify_v64_schema(db.conn()).unwrap();
        let kept: String = db
            .conn()
            .query_row("SELECT value FROM existing_cache WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kept, "kept");
    }

    #[test]
    fn concurrent_once_debounce_rule_and_action_rates_cannot_double_admit() {
        let mut once = admission_rule("once");
        once.once_per_key = true;
        let (planned, rows) = race_admissions(
            vec![once],
            admission_event("once-a", "same", None),
            admission_event("once-b", "same", None),
        );
        assert_eq!(planned, 1);
        assert_eq!(
            rows.iter().filter(|row| row.outcome == "started").count(),
            1
        );

        let mut debounce = admission_rule("debounce");
        debounce.debounce_secs = 60;
        assert_eq!(
            race_admissions(
                vec![debounce],
                admission_event("debounce-a", "a", None),
                admission_event("debounce-b", "b", None),
            )
            .0,
            1
        );

        let mut rule_rate = admission_rule("rule-rate");
        rule_rate.max_per_hour = 1;
        assert_eq!(
            race_admissions(
                vec![rule_rate],
                admission_event("rate-a", "a", None),
                admission_event("rate-b", "b", None),
            )
            .0,
            1
        );

        let mut action_a = admission_rule("action-a");
        let mut action_b = admission_rule("action-b");
        action_a.max_action_per_hour = 1;
        action_b.max_action_per_hour = 1;
        assert_eq!(
            race_admissions(
                vec![action_a, action_b],
                admission_event("action-a", "a", Some("action-a")),
                admission_event("action-b", "b", Some("action-b")),
            )
            .0,
            1
        );
    }
}
