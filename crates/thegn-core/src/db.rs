//! SQLite-backed state & history (replaces the old JSON files).
//!
//! One global DB at `$XDG_STATE_HOME/thegn/thegn.db`:
//!   repos      — every repo ever opened (the launcher's "recents")
//!   workspaces — a repo opened as a zellij session (one session per repo)
//!   worktrees  — thegn-managed worktrees (one per zellij tab; keyed by path)
//!
//! git is the source of truth for worktrees on disk, and live `zellij
//! list-sessions` for sessions; this is a cache + history layer. rusqlite is
//! bundled, so there's no system sqlite dependency.

pub use crate::db_lanes::{
    LaneRow, LaneVerification, NewLane, VerificationClaim, VerificationResult,
};
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

#[path = "db_open_memo.rs"]
mod db_open_memo;

/// Schema version. v3: workspace / worktree remap. v4 (native host): adds
/// `tab_layout` + `session_state` for DB-driven session resurrect (the native
/// compositor owns layout). v5: adds the `ui_state` key-value table backing the
/// sidebar's persisted view state (collapse, sort mode, bar width, pin order) —
/// purely additive. v6: tabs live *within* a worktree — the flat `tab_layout`
/// (pages encoded as " ·N" name suffixes) becomes `tab_groups` + `group_tabs`;
/// legacy rows are transformed in place and `tab_layout` is dropped.
/// v9: adds `issue_cache` (TTL'd per-repo provider cache) and `issue_links`
/// (worktree↔issue associations for badge/palette surfacing).
/// v10: adds `issue_relations` (blocking/blocked-by/duplicate/relates DAG) and
/// `issue_projects` (sprint/milestone/epic cache per repo+provider).
/// v11: adds `notifications` inbox (kind, issue ref, message, read flag).
/// v12: adds `agent_dispatches` (AI agent assignments: issue→worktree→agent).
/// v13: added the LLM-proxy state tables (removed with the AI layer before the
/// public alpha — pre-existing `proxy_*` tables are simply ignored, never
/// dropped, per the never-reset-user-data migration contract). Also formalizes
/// the already-present `container_events` / `layouts` tables under this
/// version.
/// v14: adds `group_tabs.pane_cwds` (per-leaf working directories) so
/// resurrected panes respawn where they last were.
/// v15: adds `group_tabs.pane_cmds` (per-leaf last foreground command, JSON
/// `pane id → {argv, cwd}`) so a resurrected pane can offer to relaunch the
/// program that was running after a crash or full restart.
/// v16: adds `workspaces.position` — a persistent per-workspace sort key, the
/// source of truth for sidebar workspace order (was recency). Backfilled from
/// the prior `last_active DESC` order so the first launch after upgrade looks
/// unchanged; thereafter order is manual (Ctrl+Alt+↑/↓) and stable.
/// v20: adds `worktree_disk` (size caches: disk badges, warning, `thegn disk`).
/// v22: adds `merge_queue` (fold-actor queue/results; `thegn integrate`).
/// v23: adds `group_tabs.pane_sessions` (per-leaf provider exec session JSON,
/// so native-exec panes reattach to their live remote session on restart).
/// v24: adds `forwards` (the resurrection layer for auto port forwards, `[forward]`).
/// v27: adds `registers` (persisted vim yank registers; `"+` never persisted).
/// v28: re-keys `my_work_cache` to per-scope rows (repo root, or `"*"` for all).
/// v29: adds `group_tabs.scrollback_snapshot` (per-leaf captured scrollback tail,
/// JSON `pane id → text`) so a resurrected pane repaints its recent history
/// instead of a blank screen. Additive; absent/NULL on pre-v29 rows = no history.
/// v30: adds `hosts` + `host_inventory` + `host_events` (see [`crate::host_db`]).
/// v31: adds `loc_cache.report_json` (per-language tokei breakdown; [`crate::loc`]).
/// v32: adds `repo_trust` (TOFU approvals for repo overlays; [`crate::repo_trust`]).
/// v33: adds `zones` + `workspaces.zone_id` ([`crate::zone`]). `pub` for host-side
/// schema-mismatch messaging.
/// v34: adds `host_capacity`/`host_tenancy`/`placement_health`/`placement_events`
/// (the placement engine; see [`crate::db_placement`]).
/// v35: `hosts` gains `headroom_json`/`last_headroom` (the measured layer).
/// v36: adds `compute_budgets`/`compute_meters` (see [`crate::db_compute`]).
/// v37: adds `intents` (the CLI→compositor mailbox behind `thegn open`;
/// see [`crate::store::IntentStore`]).
/// v38: adds `iroh_tokens` (per-sandbox auth tokens for the iroh call-home reach;
/// see `crate::db_iroh`).
/// v39: adds `worktree_hibernations` (snapshot-then-destroy bookkeeping; see
/// [`crate::store::HibernationStore`] — DDL in `db_migrate`).
/// v40: adds `daemons`/`session_leases`/`pairings` (the control-plane registry;
/// see [`crate::store::ControlStore`] — DDL in `db_control`).
/// v45: `issue_cache`/`issue_projects` re-keyed `(repo_root, provider)` →
/// `(repo_root, provider, account)` for multiple named accounts per provider.
/// Pure caches → drop + recreate (the background refresh repopulates).
/// v46: one-time read-flag cleanup of the spurious `process_failed` notification
/// pile (no schema change) — see the post-batch migration in `open_at`.
/// v48: adds `worktree_titles` (the last OSC window title per worktree, so the
/// sidebar keeps a worktree's dynamic title across switches, parking, cold
/// resurrects, and restarts — seeded at startup, refreshed live).
/// v50: re-keys `attention_acks` to `(worktree_path, reason)` and adds an
/// `episode` column, so several needs-you signals on one worktree can be acked
/// independently and a cache-derived signal (CI run, PR head commit) has a
/// restart-durable episode identity instead of a bare null `since`.
/// v51: adds `pr_queue` (the PR queue — queued pull requests on a forge, their
/// blocker, agent budget, and last observed head; see [`crate::pr_queue`]).
/// Keyed by `<repo_root>#<number>` rather than a worktree path, because a queued
/// PR need not have a local checkout.
/// v52: adds `calendar_events` (per-account event cache, one row per event so
/// an incremental sync can apply tombstones without a full refetch) and
/// `calendar_sync` (per-account cursor + last-fetch bookkeeping). Both are pure
/// caches — the provider is the source of truth — so they are always safe to
/// drop and let the next sync repopulate.
/// v53: adds `usage_samples` (one row per AI-account rate-limit window per poll)
/// — the history behind the usage sparkline and the reset-window forecast. A
/// pure cache: the provider is the source of truth, so it is always safe to drop
/// and let the next poll repopulate. Pruned to `[usage] history_days`.
/// v54: adds `projects` + `workspaces.project_id` ([`crate::store::ProjectStore`]) —
/// a grouping layer above workspaces (the zones *shape*, zero policy). Membership
/// is a nullable `workspaces.project_id` (NULL = unprojected); exclusive by
/// construction. No cross-repo feature link rows are stored (feature sets are
/// derived from git). DDL in `db_migrate`.
///
/// v55: adds `model_proxy_requests` (per-request metadata audit rows for the
/// resurrected model proxy — timings, tokens incl. cache-read/creation, cost,
/// caller scope; never any message content) and `model_proxy_budget_state`
/// (per-scope rolling-window spend accumulators). Both are fresh names — the
/// orphaned pre-alpha `proxy_*` tables are never reused, migrated, or dropped.
///
/// v56: adds four nullable columns to `agent_dispatches` — `stage`,
/// `parent_id`, `session_id`, `artifact_path` — so one roster row can say which
/// pipeline stage it is, which row it was chunked out of, which daemon session
/// runs it, and where its handoff artifact lives. Purely additive idempotent
/// `ALTER`s in `db_migrate::additive_schema`; every pre-v56 row reads
/// back `NULL` (⇒ `None`), which is exactly the pre-change behaviour. The
/// roster gains columns, never transitions: no thegn code path advances a
/// `stage`.
///
/// v57: adds `session_attention` — the live "raised hand" state, one row per
/// daemon session, deleted the moment the user answers. An `OSC 9` /
/// `OSC 777;notify` signal is state, not an event, so it no longer appends one
/// `agent_attention` inbox row per agent turn (THE-68); the same bump marks the
/// unread rows of that old pile read, once. Pure cache: losing the table costs
/// one stale-free hydration.
///
/// v58: no DDL — a one-time data fix. `agent_dispatches.dispatched_at_ms` rows
/// written while `put_agent_dispatch` stored `util::now()` hold SECONDS in a
/// column every reader treats as milliseconds, so they render as ~20 671 days
/// old. The write side was fixed; those rows never were. This bump multiplies
/// them by 1000. See [`crate::issue::normalize_dispatch_ms`], the read-side
/// guard for values that never pass through this migration.
///
/// v67: adds the bounded CI log cache and autofix handoff dedupe table.
/// Purely additive; CI remains a best-effort cache and the provider is the
/// source of truth.
///
/// v61: adds `agent_dispatches.report` (the worker's structured handoff
/// summary, ≤16 KiB) and the `agent_dispatch_notes` table (per-row progress
/// queue; kept separate from `agent_dispatches.note` which is the daemon's
/// transport-retry observer ledger). Purely additive — a pre-v61 row reads
/// back `report = None`, which is exactly the pre-change behaviour.
///
/// v62: adds `session_forks`, a credential-free lineage cache. Live fork
/// recipes remain daemon memory only; the cache cannot resurrect a process.
///
/// v63: adds `pr_review_cache`, one complete PR review snapshot per canonical
/// worktree key. It is a best-effort cache; the branch, PR number, and head OID
/// are retained beside the JSON so stale feedback cannot silently attach to a
/// different PR.
///
/// v64: adds trusted automation throttle/override state and a bounded audit
/// log (THE-21). Both are cache/audit data; action truth remains in catalog
/// providers.
///
/// v65: adds nullable review-task identity/revision/prompt metadata and durable
/// forge-action retry bookkeeping to `agent_dispatches`, and freezes active
/// review-task inputs so one newer snapshot is retained on the same row until
/// the active handoff can safely finish or promote it (THE-22). A partial
/// unique index makes `(task_kind, source_key)` one durable task even under
/// concurrent refreshes.
///
/// THE-21 and THE-22 both originally claimed v64 while in flight; THE-22 takes
/// 65 because its columns are additive on top of THE-21's tables. A single
/// racing integer is the wrong allocation mechanism — see the pipeline
/// follow-ups.
///
/// This build also adds, as guarded idempotent ALTERs rather than a version of
/// their own, `agent_dispatches.exit_code` / `.exited_at_ms` and the
/// `pipeline_leases` table: the worker's recorded exit (so a row still
/// `running` because nobody closed it is distinguishable from one whose worker
/// is alive — the 2026-08-29 conflation) and monitor ownership.
///
/// v66 adds `autopilot_runs`, the provider-qualified issue claim/correlation
/// journal. It is additive and never replaces the existing dispatch roster or
/// issue cache.
///
/// v67: adds the bounded CI log cache and autofix handoff dedupe table.
/// Purely additive; CI remains a best-effort cache and the provider is
/// the source of truth.
/// v68: separates the daemon's actual TCP bind address from its advertised
/// client-facing control origin.
/// v69: adds the exact worktree identity ledger and nullable compatibility
/// columns on the legacy path/tab registries. Admission remains a background
/// Git-verification responsibility; schema migration performs no Git or
/// filesystem I/O.
/// v70: the supervisor's validation and approval ledgers.
/// v71: `agent_dispatches.run_gen`, the launch fencing generation that binds a
/// worker exit stamp to the exact session and run (additive column).
/// v72: `agent_dispatches.native_session_id`, the harness-native conversation id
/// of the current run, fenced by `(id, session_id, run_gen)` and cleared on
/// every run publication (additive nullable column).
/// v73: `agent_dispatches.status_changed_at_ms`, stamped by a trigger on every
/// `status` write so a stale `spawning` row (daemon crash mid-relaunch) is
/// recognisable without a per-call-site stamp (additive nullable column).
/// v74: `pr_queue.ci_rerun_head`, the head OID whose one automatic CI rerun
/// allowance has been reserved (additive nullable column).
/// v75: `calendar_events.href`, the opaque provider resource key for cached
/// calendar components (additive nullable column).
/// v76: `agent_dispatches.report_head_oid`, the HEAD captured when a report is
/// filed (additive nullable column).
/// v77: `agent_dispatches.chunk_scope`, the immutable admitted file scope.
/// v78: bounded pipeline leases and an expiry index.
/// v79: canonical dispatch statuses and admission lookup indexes.
/// v80: bind PR queue rows to the forge PR URL observed at enqueue.
/// v81: shares.generation, the share run that owns the row (THE-340).
/// v82: bind PR queue keys to forge/project and fence checkout rebinding.
/// v83: claim and fence merge queue rows before a drain processes them.
/// v84: calendar_events.rid, the RECURRENCE-ID key; primary key (account, uid, rid).
/// v85: agent_dispatches.override_*, the durable record of a forced set-status (THE-270).
/// v86: agent_dispatches.retry_*, the durable run-fenced transport-retry budget (THE-239).
/// v87: merge_queue.branch_ref/candidate_oid, the branch identity captured at enqueue (THE-230).
/// v88: hashed per-row worker capabilities for dispatch report/note (THE-206).
/// v89: append-only pipeline gate attestations from the trusted runner (THE-207).
/// v90: agent_dispatches.lead_lease, the Lead lease a pipeline row was claimed under (THE-208).
/// v91: pr_queue.agent_claim_*, the PR-agent lease (THE-546).
/// v92: calendar_reminder_claims, the durable at-most-once reminder firing ledger (THE-461).
/// v93: the roster order index (THE-259): every roster reader orders by dispatched_at_ms DESC, id DESC.
/// v94: merge_queue.enqueue_common_dir + enqueue_admin_dir, repository and worktree identity captured at enqueue (THE-230).
/// v95: durable usage-alert claims and legacy inbox compaction (THE-1386).
/// v96: merge_queue_events, the audit trail of operator retry/remove/clear transitions (THE-229).
/// v97: merge_queue_events.target_base_oid, the target base a drain landing replaced (THE-395).
/// v98: pipeline_leases.generation + pipeline_lease_fence, the Lead-lease fencing generation (THE-208).
/// v99: ci_log_cache.context + ci_autofix_dedupe.context, provider context of CI logs and autofix claims (THE-550).
/// v100: calendar_diagnostics, per-account parser diagnostic counts of the last applied calendar page (THE-468).
/// v101: shares.owner_pid + shares.owner_start_ticks, the share start process that owns a share row (THE-341).
/// v102: issue_links.provider + issue_links.account, the exact tracker account a worktree's linked issue came from (THE-324).
/// v103: ci_log_cache.attempt + ci_log_cache.redaction_changed, the provider run attempt a cached log was captured for and whether the redactor changed its text (THE-543, THE-544).
/// v104: daemons(scope, heartbeat_at) index, the newest-first read of one scope's registry rows (THE-295).
/// v105: ci_autofix_dedupe.attempt joins the primary key, the provider run attempt a CI autofix claim belongs to (THE-543).
/// v106: workspace_clone_provenance, the credential-free origin, state and owner of each URL clone destination (THE-366).
/// v107: merge_queue.landed_source_oid + landed_target_base_oid, the source tip and target base a drain landing folded and replaced (THE-401).
/// v108: pr_queue.agent_outcome + agent_outcome_gen + agent_outcome_at, what the last PR-agent run did to the PR head, scoped to its lease generation (THE-549).
/// v109: worktrees.sandbox_profile, an optional per-worktree sandbox profile pin (THE-1886).
/// v110: agent_dispatches.dispatch_kind, the typed trust class (plain/stage/legacy_held) of a roster row (THE-241).
/// v111: automation_rules, Lead-authored automation rules stored with origin = lead (THE-2181).
/// v112: autonomy on agent_dispatches and automation_runs (THE-2195).
/// v113: lane rule id, automation proposals, approval push nonces (THE-2200/2202).
/// v114: producer leases (single headless producer per kind, THE-2208).
/// v116: producer kinds beyond the four (the CHECK list dropped; ProducerKind::parse gates rows) and inbox account state (THE-2214).
/// v117: pr_queue.admission_refusal + admission_refusal_head, the typed reason
/// the last PR-agent dispatch for a head was refused (THE-1991). Purely
/// additive; a pre-v117 row reads back as no refusal.
///
/// v118: remote_health (latest + previous sampler reading per remote sandbox)
/// and remote_events (bounded journal), OpenSpec remote-sandbox-visibility
/// (THE-2712). Purely additive new tables.
/// v119: canonicalize pipeline roster issue identities, resolving unprefixed
/// aliases only when one provider is present and reporting ambiguous aliases.
/// v120: drops legacy undo marks whose key is not a registered host-side
/// worktree key; ambiguous sandbox paths cannot be safely migrated.
/// v121: stores the claim-time Lead holder and lease generation on dispatches.
/// v122: stores whether the merge-gate result used the sealed runner.
/// v123: quarantines invalid legacy pipeline lease identities and constrains stored identity bytes.
/// v124: durable lane queue rows and lane event log (THE-2963).
/// v125: verified failed-job identities retained independently of CI log eviction.
/// v126: cloud worker ledger and event log (THE-2877). Purely additive new tables.
/// v127: bounded sandbox backend hint cache (THE-3109).
/// v128: durable sandbox backend hint generation fence (THE-3109).
/// v129: exact-head lane verification reviews, claims and results (THE-2967-S1).
/// v130: versioned durable warm-spare ownership rows (THE-527-S1-S1).
/// v131: indexes notification identity lookups used to deduplicate source events.
/// v132: warm-pool quarantine diagnostics.
/// v133: durable route-to-host credential publication progress (THE-528).
/// v134: per-worktree pull-request file viewed state (THE-128).
/// v135: physical worktree/repository identities for local merge enqueue snapshots (THE-230).
/// v136: nullable device metadata on pairing rows (THE-3142-S1).
/// v137: worker budgets, slot leases and daily spend (THE-2879); rebuilds
/// `cloud_workers` so its state CHECK admits `paused_budget`.
/// v138: shared sandbox backend recheck epoch (THE-3109).
/// v139: distinguishes provider snapshot rows from live-pane suspension rows
/// in `worktree_hibernations`, preserving every pre-existing row as a snapshot
/// (THE-3074).
/// v140: CI log rows are keyed by provider run attempt as well as job identity.
/// v141: immutable client stage-launch intent on the dispatch roster (THE-272).
/// v142: normalized model-proxy request, attempt, receipt and scope allocation ledger (THE-2257).
/// v143: tenant-scoped model-proxy idempotency, memberships, holds and adjustments.
/// v144: value-free credential inventory, leases and audit history (THE-3718).
/// v145: pairings.allow_topics, the user-level view topics a pairing may read (default none).
/// v146: control_idempotency, durable exactly-once claims and replay responses for control API mutations.
/// v147: index remote_events.at_ms so the global age trim is an indexed range delete
/// instead of a full journal scan on every append (HUNT2-perf-core-38).
/// v148: agent_dispatches.daemon_epoch, the boot epoch of the daemon hosting a run (THE-4042).
/// v149: cloud_workers.branch, the branch a cloud session publishes on (THE-4593).
/// v149: lead_events, the Lead control-call log behind `thegn lead log` (THE-4058).
/// v150: reconcile both independent v149 additions so databases from either lane
/// receive both schemas when opened after the merge.
/// v151: agent_dispatches.launch_backend + launch_env, recorded with native_session_id at launch (THE-4640).
pub const SCHEMA_VERSION: i64 = 151;

/// Escape hatch for [`schema_refusal`] — set to `1`/`true` to run a build older
/// than the on-disk schema anyway (read-only, as before). Deliberately awkward:
/// the tolerant open is a debugging affordance now, not a default.
pub const ALLOW_OLD_BUILD_ENV: &str = "THEGN_ALLOW_SCHEMA_DOWNGRADE";

/// Whether this build must refuse to operate a database at `on_disk`.
///
/// # Why refusing beats tolerating
///
/// The schema is additive, so an older build's *named-column* reads still
/// work — which is what made tolerance look safe. What it cannot do is see
/// columns and tables the newer build writes, and the pipeline roster is
/// exactly that kind of state: on 2026-08-29 a v57 daemon drove a v62 roster
/// for hours, could not see the `report` column the newer build gated
/// completion on, and re-dispatched work it believed unfinished — while
/// emitting 326,912 identical mismatch warnings. A build that cannot see the
/// state it is deciding on must not decide.
///
/// Pure, so the policy is unit-testable without a database or an environment.
pub fn schema_refusal(on_disk: i64, build: i64, allow_override: bool) -> Option<String> {
    if on_disk <= build || allow_override {
        return None;
    }
    Some(format!(
        "database schema v{on_disk} was written by a newer thegn than this build (v{build}).\n\
         Refusing to run: this build cannot see the columns the newer one writes, so it would \
         mis-read live state (a pipeline roster, a merge queue) and act on the gap.\n\
         Fix: rebuild or reinstall thegn so the binary matches the database \
         (`just build` in a checkout, `nix profile upgrade` for an installed copy), and make \
         sure the daemon is restarted from the same build as the CLI \
         (`thegn doctor` prints both).\n\
         Upgrade, rollback and backup steps: the `upgrading-and-uninstalling` help page \
         (F1 in thegn, or docs/help/upgrading-and-uninstalling.md in the source tree).\n\
         Override (read-only, for debugging only): {ALLOW_OLD_BUILD_ENV}=1"
    ))
}

/// The state DB's on-disk `user_version`, read through a read-only connection.
///
/// Deliberately independent of [`Db::open`]: when the schema is NEWER than this
/// build, `open` refuses — and that is exactly the moment `thegn doctor` most
/// needs to print the two numbers. `None` when there is no database yet or it
/// cannot be read at all.
pub fn on_disk_schema_version() -> Option<i64> {
    let path = db_path();
    if !path.exists() {
        return None;
    }
    let conn =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.query_row("PRAGMA user_version", [], |r| r.get(0)).ok()
}

/// Read the [`ALLOW_OLD_BUILD_ENV`] escape hatch.
fn schema_downgrade_allowed() -> bool {
    matches!(
        std::env::var(ALLOW_OLD_BUILD_ENV).as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// The process kind presented to `[database].migration_authority`.
///
/// A controller is a long-lived owner of the shared state (the interactive
/// compositor, bare pane daemon, or `serve`). Everything else is a client — in
/// particular, worker-side CLI commands found through a worktree's `PATH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationActor {
    Controller,
    Client,
}

/// A typed refusal to advance the canonical shared database schema.
///
/// Callers that need to preserve schema-specific failure state (notably the
/// compositor hydration path) can downcast an [`anyhow::Error`] to this type
/// instead of parsing its operator-facing message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MigrationAccessError {
    /// The database was advanced by a newer build. This is intentionally typed
    /// so long-lived clients can surface durable operator guidance instead of
    /// reducing the refusal to a generic "database unavailable" state.
    NewerSchema { observed: i64, supported: i64 },
    /// The process reached an existing shared schema without first installing
    /// the startup migration policy.
    PolicyUninstalled {
        database: PathBuf,
        observed: i64,
        required: i64,
    },
    /// This build must migrate an older database, but another thegn process
    /// (almost always the background daemon an upgrade left running) still holds
    /// the old schema's shared lease. Typed so the host can explain it and offer
    /// `thegn daemon stop` instead of showing a bare refusal.
    OldSchemaInUse { database: PathBuf },
}

impl std::fmt::Display for MigrationAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewerSchema {
                observed,
                supported,
            } => match schema_refusal(*observed, *supported, false) {
                Some(message) => f.write_str(&message),
                // The variant is publicly constructible; formatting one whose
                // versions are not ordered must not panic.
                None => write!(
                    f,
                    "database schema v{observed} was refused as newer than this build (v{supported})"
                ),
            },
            Self::PolicyUninstalled {
                database,
                observed,
                required,
            } => write!(
                f,
                "refusing to migrate canonical shared database {} from schema v{observed} to v{required}: no database migration policy is installed; an explicit migration grant is required. Launch the configured controller after rebuilding it",
                database.display()
            ),
            Self::OldSchemaInUse { database } => write!(
                f,
                "cannot migrate {} while an older thegn process holds its schema; run `{STOP_DAEMON_COMMAND}` to stop it, then retry",
                database.display()
            ),
        }
    }
}

impl std::error::Error for MigrationAccessError {}

/// The shell command that clears an [`MigrationAccessError::OldSchemaInUse`] refusal.
pub const STOP_DAEMON_COMMAND: &str = "thegn daemon stop";

/// The state database file this process would open (for diagnostics and
/// read-only discovery when a migration is refused).
pub fn state_db_path() -> PathBuf {
    db_path()
}

/// The kind of database access an operation requires from a compatibility
/// handle.  This is deliberately separate from migration authority: being
/// allowed to use an already-supported shape never grants permission to
/// advance that shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaRequirementAccess {
    Read,
    ReadWrite,
}

impl std::fmt::Display for SchemaRequirementAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read => f.write_str("read"),
            Self::ReadWrite => f.write_str("read/write"),
        }
    }
}

/// A closed catalog of shared-state operations which may deliberately run on
/// an older schema.  Adding a compatibility path therefore requires adding a
/// typed declaration here; callers cannot manufacture an undeclared operation
/// name or version at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaOperation {
    /// Resolve whether the target repository is hosted remotely before a
    /// one-shot `thegn land` mutates git refs.
    LandRemoteTargetGuard,
    /// Resolve the remote-target guard and update sidebar folder bookkeeping
    /// for a successful one-shot `thegn land`.
    LandLifecycleBookkeeping,
}

impl SchemaOperation {
    /// Every operation presently admitted by the compatibility API. Kept
    /// public so catalog-completeness tests do not duplicate the variants.
    pub const ALL: [Self; 2] = [Self::LandRemoteTargetGuard, Self::LandLifecycleBookkeeping];

    pub const fn name(self) -> &'static str {
        match self {
            Self::LandRemoteTargetGuard => "land.remote_target_guard",
            Self::LandLifecycleBookkeeping => "land.lifecycle_bookkeeping",
        }
    }

    pub const fn access(self) -> SchemaRequirementAccess {
        match self {
            Self::LandRemoteTargetGuard => SchemaRequirementAccess::Read,
            Self::LandLifecycleBookkeeping => SchemaRequirementAccess::ReadWrite,
        }
    }

    /// Oldest schema whose declared read shape is supported by this build.
    pub const fn minimum_read_schema(self) -> i64 {
        match self {
            Self::LandRemoteTargetGuard | Self::LandLifecycleBookkeeping => 66,
        }
    }

    /// Oldest schema whose declared write shape is supported, or `None` for a
    /// read-only operation.
    pub const fn minimum_write_schema(self) -> Option<i64> {
        match self {
            Self::LandRemoteTargetGuard => None,
            Self::LandLifecycleBookkeeping => Some(66),
        }
    }

    const fn required_features(self) -> &'static [SchemaFeature] {
        match self {
            Self::LandRemoteTargetGuard => LAND_GUARD_FEATURES,
            Self::LandLifecycleBookkeeping => LAND_LIFECYCLE_FEATURES,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SchemaFeature {
    table: &'static str,
    columns: &'static [&'static str],
}

const LAND_GUARD_FEATURES: &[SchemaFeature] = &[SchemaFeature {
    table: "worktrees",
    columns: &["worktree", "location"],
}];

// These are the exact named columns used by the land-in-place lifecycle and
// the manual-land final-row projection. Schema v67 adds only CI-log tables, so
// v66 is a genuine older supported window rather than a version-stamp
// exemption.
const LAND_LIFECYCLE_FEATURES: &[SchemaFeature] = &[
    SchemaFeature {
        table: "worktrees",
        columns: &[
            "worktree",
            "branch",
            "agent",
            "created_at",
            "repo_path",
            "tab_name",
            "session_name",
            "location",
            "position",
            "sandbox_backend",
            "observed_backend",
            "folder_id",
            "env_name",
        ],
    },
    SchemaFeature {
        table: "workspaces",
        columns: &[
            "repo_path",
            "name",
            "created_at",
            "last_active",
            "kind",
            "position",
        ],
    },
    SchemaFeature {
        table: "folders",
        columns: &["folder_id", "repo_path", "name", "position", "created_at"],
    },
    SchemaFeature {
        table: "repo_slugs",
        columns: &["repo_path", "slug"],
    },
    SchemaFeature {
        table: "ui_state",
        columns: &["scope", "key", "value"],
    },
    SchemaFeature {
        table: "merge_queue",
        columns: &[
            "worktree",
            "branch",
            "target_branch",
            "status",
            "queued_at",
            "updated_at",
            "result_oid",
            "conflict_paths",
            "error_detail",
            "location",
            "agent_attempts",
        ],
    },
];

/// A typed refusal emitted before an operation-specific SQL statement can run.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchemaCompatibilityError {
    InsufficientVersion {
        operation: &'static str,
        access: SchemaRequirementAccess,
        required: i64,
        observed: i64,
    },
    MissingCapability {
        operation: &'static str,
        required: String,
        observed_schema: i64,
    },
}

impl std::fmt::Display for SchemaCompatibilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InsufficientVersion {
                operation,
                access,
                required,
                observed,
            } => write!(
                f,
                "database operation {operation} requires {access} compatibility with schema v{required}, but the database is v{observed}"
            ),
            Self::MissingCapability {
                operation,
                required,
                observed_schema,
            } => write!(
                f,
                "database operation {operation} requires capability {required}, but it is absent from schema v{observed_schema}"
            ),
        }
    }
}

impl std::error::Error for SchemaCompatibilityError {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MigrationPolicy {
    authority: crate::config::MigrationAuthority,
    actor: MigrationActor,
    pinned_executable: Option<PathBuf>,
    current_executable: Option<PathBuf>,
}

struct MigrationLease {
    database: PathBuf,
    file: std::fs::File,
}

struct MigrationRuntime {
    policy: MigrationPolicy,
    /// Once this process has opened the shared DB, keep a shared schema lease
    /// for its lifetime. A migrator needs the exclusive side of the same lock,
    /// so a rebuilt controller cannot advance the schema underneath an older
    /// controller that is still making decisions from it.
    lease: Mutex<Option<MigrationLease>>,
}

static MIGRATION_RUNTIME: OnceLock<MigrationRuntime> = OnceLock::new();

fn canonical_executable(path: &str) -> Result<PathBuf> {
    let expanded = PathBuf::from(util::expand_tilde(path.trim()));
    if !expanded.is_absolute() {
        anyhow::bail!(
            "[database] migration_executable must be an absolute path (got {})",
            expanded.display()
        );
    }
    std::fs::canonicalize(&expanded).map_err(|e| {
        anyhow::anyhow!(
            "cannot resolve [database] migration_executable {}: {e}",
            expanded.display()
        )
    })
}

/// Install the startup-only migration policy before the first shared DB open.
///
/// Re-installing the identical policy is harmless (`open` can fall through to
/// the compositor after first trying delivery). A different second install is
/// refused: changing schema authority live would make the process-lifetime
/// lease ambiguous.
pub fn install_migration_policy(
    cfg: &crate::config::DatabaseConfig,
    actor: MigrationActor,
) -> Result<()> {
    let pinned_executable = if cfg.migration_executable.trim().is_empty() {
        None
    } else {
        Some(canonical_executable(&cfg.migration_executable)?)
    };
    // `self_exe_path`, not `current_exe`: once the binary is rebuilt in place
    // the raw value carries Linux's `" (deleted)"` marker, `canonicalize` then
    // fails, and this drops to `None` — which never equals `pinned_executable`,
    // so the configured controller silently stops being recognized as one and
    // migrations are refused with a message about the wrong executable.
    let current_executable =
        crate::util::self_exe_path().and_then(|p| std::fs::canonicalize(p).ok());
    let policy = MigrationPolicy {
        authority: cfg.migration_authority,
        actor,
        pinned_executable,
        current_executable,
    };
    if let Some(existing) = MIGRATION_RUNTIME.get() {
        if existing.policy == policy {
            return Ok(());
        }
        anyhow::bail!(
            "database migration policy was already installed for this process and cannot be changed live"
        );
    }
    MIGRATION_RUNTIME
        .set(MigrationRuntime {
            policy,
            lease: Mutex::new(None),
        })
        .map_err(|_| anyhow::anyhow!("database migration policy was installed concurrently"))
}

/// Pure authority decision, split out so all policy modes are exhaustively
/// testable without touching a process-global config or a file lock.
pub fn migration_refusal(
    authority: crate::config::MigrationAuthority,
    actor: MigrationActor,
    executable_matches: bool,
    observed: i64,
) -> Option<&'static str> {
    // Creating a database is not advancing one. At `user_version == 0` there is
    // nothing on disk for another process to be holding a stale view of, and —
    // decisively — there is no controller yet either: the whole point of the
    // policy is to elect one, so applying it to bootstrap makes a fresh install
    // unusable by every ordinary CLI, and every isolated test that spawns one.
    // Authority governs UPGRADES; `disabled` still means disabled.
    if observed == 0 && authority != crate::config::MigrationAuthority::Disabled {
        return None;
    }
    if !executable_matches {
        return Some("this executable is not the configured migration executable");
    }
    match authority {
        crate::config::MigrationAuthority::Any => None,
        crate::config::MigrationAuthority::Controller if actor == MigrationActor::Controller => {
            None
        }
        crate::config::MigrationAuthority::Controller => {
            Some("ordinary CLI processes are not database migration controllers")
        }
        crate::config::MigrationAuthority::Disabled => {
            Some("automatic database migrations are disabled")
        }
    }
}

fn schema_lock_path(database: &Path) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(".schema.lock");
    PathBuf::from(path)
}

fn open_schema_lock(database: &Path) -> Result<std::fs::File> {
    let path = schema_lock_path(database);
    crate::fsperm::open_or_create_owner_only_lock(&path)
        .map_err(|e| anyhow::anyhow!("open schema lease {}: {e}", path.display()))
}

fn try_shared_lock(file: &std::fs::File, database: &Path) -> Result<()> {
    match file.try_lock_shared() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "database schema migration is currently in progress for {}; retry shortly",
            database.display()
        ),
        Err(std::fs::TryLockError::Error(e)) => {
            anyhow::bail!("take shared schema lease for {}: {e}", database.display())
        }
    }
}

fn try_exclusive_lock(file: &std::fs::File, database: &Path) -> Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => Err(old_schema_in_use(database)),
        Err(std::fs::TryLockError::Error(e)) => {
            anyhow::bail!(
                "take exclusive schema lease for {}: {e}",
                database.display()
            )
        }
    }
}

/// Bytes a reset write-ahead log keeps on disk. Without a limit a WAL that grew
/// during one long read stays that size for good.
const JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;

/// Bound the on-disk WAL. The limit belongs to the connection and is not stored
/// in the database, so every read-write open sets it.
fn limit_journal_size(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT_BYTES)
}

/// How long a process that lost the bootstrap race waits for the creating process.
/// The same 5 s bound as the connection's SQLite busy_timeout.
const SCHEMA_BOOTSTRAP_WAIT: std::time::Duration = std::time::Duration::from_millis(5000);
/// Delay between attempts to acquire the bootstrap lease.
const SCHEMA_BOOTSTRAP_POLL: std::time::Duration = std::time::Duration::from_millis(25);

fn old_schema_in_use(database: &Path) -> anyhow::Error {
    MigrationAccessError::OldSchemaInUse {
        database: database.to_path_buf(),
    }
    .into()
}

/// Result of waiting for the schema lease on a new database.
#[derive(Debug, PartialEq, Eq)]
enum BootstrapLease {
    /// This process owns the exclusive side and can create the schema.
    Exclusive,
    /// Another process completed creation; this process owns its shared side.
    Joined(i64),
}

fn wait_for_bootstrap_lease(
    file: &std::fs::File,
    conn: &Connection,
    database: &Path,
    wait: std::time::Duration,
) -> Result<BootstrapLease> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(BootstrapLease::Exclusive),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => {
                anyhow::bail!(
                    "take exclusive schema lease for {}: {error}",
                    database.display()
                )
            }
        }

        match file.try_lock_shared() {
            Ok(()) => {
                let version = query_user_version(conn)?;
                if version >= SCHEMA_VERSION {
                    return Ok(BootstrapLease::Joined(version));
                }
                if version > 0 {
                    if let Err(error) = file.unlock() {
                        tracing::debug!(%error, "could not release bootstrap schema lease");
                    }
                    return Err(old_schema_in_use(database));
                }
                if let Err(error) = file.unlock() {
                    tracing::debug!(%error, "could not release empty bootstrap schema lease");
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => {
                anyhow::bail!(
                    "take shared schema lease for {}: {error}",
                    database.display()
                )
            }
        }

        let now = std::time::Instant::now();
        if now >= deadline {
            anyhow::bail!(
                "state database {} is still being created by another thegn process after {}ms; retry shortly",
                database.display(),
                wait.as_millis()
            );
        }
        std::thread::sleep(SCHEMA_BOOTSTRAP_POLL.min(deadline.saturating_duration_since(now)));
    }
}

fn query_user_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

fn validate_schema_operation(
    conn: &Connection,
    operation: SchemaOperation,
    observed: i64,
) -> Result<()> {
    let required = operation
        .minimum_write_schema()
        .unwrap_or_else(|| operation.minimum_read_schema());
    if observed < required {
        return Err(SchemaCompatibilityError::InsufficientVersion {
            operation: operation.name(),
            access: operation.access(),
            required,
            observed,
        }
        .into());
    }

    for feature in operation.required_features() {
        let table_exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
            [feature.table],
            |row| row.get(0),
        )?;
        if !table_exists {
            return Err(SchemaCompatibilityError::MissingCapability {
                operation: operation.name(),
                required: format!("table {}", feature.table),
                observed_schema: observed,
            }
            .into());
        }

        let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let columns = stmt.query_map([feature.table], |row| row.get::<_, String>(0))?;
        let columns: std::collections::HashSet<String> =
            columns.collect::<rusqlite::Result<_>>()?;
        for column in feature.columns {
            if !columns.contains(*column) {
                return Err(SchemaCompatibilityError::MissingCapability {
                    operation: operation.name(),
                    required: format!("{}.{}", feature.table, column),
                    observed_schema: observed,
                }
                .into());
            }
        }
    }
    Ok(())
}

/// Holds both the in-process lease slot and the cross-process exclusive lock
/// throughout the entire migration batch. A successful migration calls
/// [`MigrationGuard::finish`] to join the lifetime shared lease and re-check the
/// version before the new DB handle can escape. An error simply drops/unlocks
/// the guard; no partially initialized `Db` is returned.
struct MigrationGuard {
    /// `None` in a process that installed no migration policy: it takes the
    /// lease only to create the schema and keeps nothing afterwards.
    slot: Option<MutexGuard<'static, Option<MigrationLease>>>,
    database: PathBuf,
    file: Option<std::fs::File>,
}

impl MigrationGuard {
    fn finish(mut self, conn: &Connection) -> Result<()> {
        let file = self
            .file
            .take()
            .ok_or_else(|| anyhow::anyhow!("database migration lease disappeared"))?;
        file.unlock()
            .map_err(|e| anyhow::anyhow!("release exclusive schema lease: {e}"))?;
        // Do not leave a check/use gap after the final version stamp. If a
        // still-newer authorized controller wins the unlock race, wait for it,
        // then observe its version below and refuse this now-older process.
        file.lock_shared()
            .map_err(|e| anyhow::anyhow!("join shared schema lease: {e}"))?;
        let observed = query_user_version(conn)?;
        if schema_refusal(observed, SCHEMA_VERSION, false).is_some() {
            let _ = file.unlock();
            return Err(MigrationAccessError::NewerSchema {
                observed,
                supported: SCHEMA_VERSION,
            }
            .into());
        }
        if let Some(slot) = self.slot.as_mut() {
            **slot = Some(MigrationLease {
                database: self.database.clone(),
                file,
            });
        }
        Ok(())
    }
}

impl Drop for MigrationGuard {
    fn drop(&mut self) {
        let Some(file) = self.file.take() else {
            return;
        };
        let _ = file.unlock();
    }
}

struct SchemaAccess {
    version: i64,
    _migration: Option<MigrationGuard>,
}

/// Create the shared schema from a process that installed no migration policy.
///
/// Creation spans many statements and `user_version` is stamped last, so two
/// first openers that both read version 0 must not run it together: the loser
/// would find the winner's tables under version 0 and refuse the database as
/// unstamped. The same bootstrap lease the policy path uses orders them.
fn bootstrap_without_policy(conn: &Connection, database: &Path) -> Result<SchemaAccess> {
    let file = open_schema_lock(database)?;
    if let BootstrapLease::Joined(version) =
        wait_for_bootstrap_lease(&file, conn, database, SCHEMA_BOOTSTRAP_WAIT)?
    {
        return Ok(SchemaAccess {
            version,
            _migration: None,
        });
    }
    // Another opener may have finished between our first read and the lease.
    let version = query_user_version(conn)?;
    Ok(SchemaAccess {
        version,
        _migration: (version == 0).then(|| MigrationGuard {
            slot: None,
            database: database.to_path_buf(),
            file: Some(file),
        }),
    })
}

/// Join the process-lifetime shared schema lease, or (only when authorized)
/// take its exclusive side for a pending migration. Re-read `user_version`
/// after the lock is held to close the check/lock race.
fn prepare_schema_access(conn: &Connection, database: &Path, initial: i64) -> Result<SchemaAccess> {
    let Some(runtime) = MIGRATION_RUNTIME.get() else {
        // Bootstrap is explicitly allowed: there is no prior application
        // schema to advance and therefore no stale reader to protect. A
        // current/newer schema also needs no migration authority. The unsafe
        // case is an existing canonical schema that this build would advance.
        if initial > 0 && initial < SCHEMA_VERSION {
            return Err(MigrationAccessError::PolicyUninstalled {
                database: database.to_path_buf(),
                observed: initial,
                required: SCHEMA_VERSION,
            }
            .into());
        }
        if initial == 0 {
            return bootstrap_without_policy(conn, database);
        }
        return Ok(SchemaAccess {
            version: initial,
            _migration: None,
        });
    };
    let mut slot = runtime
        .lease
        .lock()
        .map_err(|_| anyhow::anyhow!("database schema lease was poisoned"))?;

    if let Some(lease) = slot.as_ref()
        && lease.database == database
    {
        return Ok(SchemaAccess {
            version: query_user_version(conn)?,
            _migration: None,
        });
    }
    if let Some(lease) = slot.take() {
        let _ = lease.file.unlock();
    }

    let mut observed = initial;
    if observed >= SCHEMA_VERSION {
        let file = open_schema_lock(database)?;
        try_shared_lock(&file, database)?;
        observed = query_user_version(conn)?;
        if observed >= SCHEMA_VERSION {
            *slot = Some(MigrationLease {
                database: database.to_path_buf(),
                file,
            });
            return Ok(SchemaAccess {
                version: observed,
                _migration: None,
            });
        }
        // A migration/downgrade landed between the first version read and our
        // shared lock. Release and make the authority decision under exclusive.
        let _ = file.unlock();
    }

    let executable_matches = match &runtime.policy.pinned_executable {
        None => true,
        Some(pin) => runtime.policy.current_executable.as_ref() == Some(pin),
    };
    if let Some(reason) = migration_refusal(
        runtime.policy.authority,
        runtime.policy.actor,
        executable_matches,
        observed,
    ) {
        let pin = runtime
            .policy
            .pinned_executable
            .as_ref()
            .map(|p| format!(" (configured executable: {})", p.display()))
            .unwrap_or_default();
        anyhow::bail!(
            "refusing to migrate database schema v{observed} to v{SCHEMA_VERSION}: {reason}{pin}. Launch the configured controller after rebuilding it"
        );
    }

    let file = open_schema_lock(database)?;
    if observed == 0 {
        match wait_for_bootstrap_lease(&file, conn, database, SCHEMA_BOOTSTRAP_WAIT)? {
            BootstrapLease::Exclusive => {}
            BootstrapLease::Joined(version) => {
                *slot = Some(MigrationLease {
                    database: database.to_path_buf(),
                    file,
                });
                return Ok(SchemaAccess {
                    version,
                    _migration: None,
                });
            }
        }
    } else {
        try_exclusive_lock(&file, database)?;
    }
    observed = query_user_version(conn)?;
    if observed >= SCHEMA_VERSION {
        // Another authorized controller completed the migration before this
        // process won the lock. Join as a normal lifetime reader.
        let _ = file.unlock();
        try_shared_lock(&file, database)?;
        *slot = Some(MigrationLease {
            database: database.to_path_buf(),
            file,
        });
        return Ok(SchemaAccess {
            version: observed,
            _migration: None,
        });
    }

    Ok(SchemaAccess {
        version: observed,
        _migration: Some(MigrationGuard {
            slot: Some(slot),
            database: database.to_path_buf(),
            file: Some(file),
        }),
    })
}
pub struct Db {
    conn: Connection,
    /// On-disk `user_version` when newer than [`SCHEMA_VERSION`] (a newer build wrote this shared file), else `None`.
    pub(crate) schema_mismatch: Option<i64>,
    /// Expired read notifications deleted by this handle's startup prune.
    /// Zero unless this handle's open actually committed a prune.
    startup_pruned_notifications: usize,
    /// Shared-cache URI of a named in-memory database, so [`Db::open_peer`]
    /// can reach it (SQLite reports an empty filename for memory databases).
    memory_uri: Option<String>,
    /// True when this read-only handle used SQLite's immutable URI mode, so a
    /// peer keeps the same no-write, no-sidecar contract.
    immutable_read_only: bool,
    /// Counts this handle in [`live_db_handles`] until it is dropped.
    _live: LiveHandle,
    /// Gate slot held for the connection's lifetime when opened via [`Db::open`]; declared
    /// last so it is returned only after `conn` has closed.
    _slot: Option<crate::db_conn_gate::ConnSlot>,
}

/// Number of `Db` handles currently alive in this process.
static LIVE_DB_HANDLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Live `Db` handles in this process: every one holds a SQLite connection and
/// therefore file descriptors on the state database (a main-file descriptor,
/// and the WAL and shared-memory files while it is in WAL mode). Long-lived
/// background loops must not hold one across awaits or other work: the idle
/// descriptor ceiling (`bench-idle`'s `db_fds`) is only deterministic while
/// this stays small. One relaxed atomic per open and per drop.
pub fn live_db_handles() -> usize {
    LIVE_DB_HANDLES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Counts one live [`Db`]; dropping it uncounts.
struct LiveHandle(&'static std::sync::atomic::AtomicUsize);

impl LiveHandle {
    fn new() -> Self {
        Self::on(&LIVE_DB_HANDLES)
    }

    fn on(counter: &'static std::sync::atomic::AtomicUsize) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for LiveHandle {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

static BACKGROUND_WORKER_HOOK: OnceLock<fn()> = OnceLock::new();

/// Install the host's policy for core-owned background worker threads.
/// Registration is first-set-wins so core remains independent of host crates.
pub fn set_background_worker_hook(hook: fn()) {
    if BACKGROUND_WORKER_HOOK.set(hook).is_err() {
        tracing::debug!("background worker hook was already installed");
    }
}

fn enter_background_worker() {
    if let Some(hook) = BACKGROUND_WORKER_HOOK.get() {
        hook();
    }
}

static SEMANTIC_SWEEP_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SEMANTIC_SWEEP_PATH: OnceLock<PathBuf> = OnceLock::new();
static SEMANTIC_SWEEP_STARTED: std::sync::Once = std::sync::Once::new();
static MEMORY_DB_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Opt in long-lived compositor and daemon processes to the semantic-index growth bound.
/// Short CLI processes must not leave a second SQLite connection open when they exit.
pub fn enable_semantic_sweep() {
    SEMANTIC_SWEEP_ENABLED.store(true, std::sync::atomic::Ordering::SeqCst);
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    maybe_start_semantic_sweep();
}

fn semantic_sweep_should_start(enabled: bool, path: Option<&Path>) -> bool {
    enabled && path.is_some()
}

fn maybe_start_semantic_sweep() {
    let enabled = SEMANTIC_SWEEP_ENABLED.load(std::sync::atomic::Ordering::SeqCst);
    if let Some(path) = SEMANTIC_SWEEP_PATH.get()
        && semantic_sweep_should_start(enabled, Some(path.as_path()))
    {
        SEMANTIC_SWEEP_STARTED.call_once(|| {
            // The bounded, idempotent sweep is intentionally detached.
            if let Err(error) = spawn_semantic_sweep(path.clone()) {
                tracing::debug!(%error, "could not start semantic entity prune worker");
            }
        });
    }
}

/// A no-migration handle for one cataloged operation on an already-existing
/// schema. When present, the shared lease prevents an authorized controller from
/// migrating the file while this operation is using the older shape.
pub struct CompatibleDb {
    db: Db,
    operation: SchemaOperation,
    _schema_lease: Option<std::fs::File>,
}

impl CompatibleDb {
    pub fn db(&self) -> &Db {
        &self.db
    }

    pub const fn operation(&self) -> SchemaOperation {
        self.operation
    }
}

fn spawn_semantic_sweep(path: PathBuf) -> std::io::Result<std::thread::JoinHandle<()>> {
    crate::thread_name::try_spawn_named("thegn-sem-prune", move || {
        enter_background_worker();
        match Db::open_connection(&path, std::time::Duration::from_millis(5000)) {
            Ok(conn) => {
                if let Err(error) = conn.busy_timeout(std::time::Duration::from_millis(5000)) {
                    tracing::warn!(%error, "semantic prune sweep failed");
                    return;
                }
                let sweep_db = Db {
                    conn,
                    schema_mismatch: None,
                    startup_pruned_notifications: 0,
                    _live: LiveHandle::new(),
                    _slot: None,
                    memory_uri: None,
                    immutable_read_only: false,
                };
                if let Err(error) = sweep_missing_semantic_files(&sweep_db, 512) {
                    tracing::warn!(%error, "semantic prune sweep failed");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "semantic prune sweep failed");
            }
        }
    })
}

/// Keep a decoded notification row, or log and return its decode error. A
/// legacy or hand-edited row with an unexpected NULL or type must not vanish
/// from the inbox, unread feed or badge counts without a trace.
fn log_undecodable_notification_row<T>(row: rusqlite::Result<T>, query: &str) -> Result<T> {
    match row {
        Ok(row) => Ok(row),
        Err(error) => {
            tracing::warn!(
                target: "thegn::db",
                query,
                %error,
                "notification row failed to decode"
            );
            Err(error.into())
        }
    }
}

impl Db {
    fn read_only_file_exists(path: &std::path::Path) -> Result<bool> {
        let link = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context(format!("inspect state database at {}", path.display())));
            }
        };
        let metadata = if link.file_type().is_symlink() {
            std::fs::metadata(path).map_err(|error| {
                anyhow::Error::new(error)
                    .context(format!("resolve state database at {}", path.display()))
            })?
        } else {
            link
        };
        if metadata.is_file() {
            Ok(true)
        } else {
            anyhow::bail!(
                "state database path is not a regular file: {}",
                path.display()
            )
        }
    }

    /// Read the schema version through this database handle.
    pub fn schema_version(&self) -> Result<i64> {
        query_user_version(&self.conn)
    }

    /// Open another connection to the same backing store as this handle.
    /// Named in-memory databases stay alive while the original handle is held,
    /// which lets daemon workers release the service mutex before resolution.
    /// A read-only handle yields a read-only peer with the same immutable or
    /// WAL-aware mode.
    #[track_caller]
    pub fn open_peer(&self) -> Result<Db> {
        if let Some(uri) = &self.memory_uri {
            let conn = Connection::open_with_flags(
                uri,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                    | rusqlite::OpenFlags::SQLITE_OPEN_URI
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            let mut peer = Self::init(conn)?;
            peer.memory_uri = Some(uri.clone());
            Ok(peer)
        } else {
            let path = connection_file(&self.conn)
                .ok_or_else(|| anyhow::anyhow!("database connection has no backing path"))?;
            if self.conn.is_readonly("main")? {
                let peer = if self.immutable_read_only {
                    Self::open_read_only_at(&path)?
                } else {
                    Self::open_read_only_wal_at(&path)?
                };
                return peer.ok_or_else(|| anyhow::anyhow!("database backing file disappeared"));
            }
            Self::open_existing_write_at(&path)?
                .ok_or_else(|| anyhow::anyhow!("database backing file disappeared"))
        }
    }

    /// Open an existing database for writes without bootstrapping, migrating,
    /// changing journal mode, or running startup pruning. Callers must hold the
    /// shared maintenance lease before using the returned handle.
    #[track_caller]
    pub fn open_existing_write_at(path: &std::path::Path) -> Result<Option<Db>> {
        crate::db_open_stats::note_attempt(std::panic::Location::caller());
        refuse_real_state_write(path)?;
        // Only a missing file is absence. A directory, a dangling link or a
        // path that cannot be inspected is an error, not an empty store.
        if !Self::read_only_file_exists(path)? {
            return Ok(None);
        }
        restrict_database_files_to_owner(path);
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        let ver = query_user_version(&conn).with_context(|| {
            format!(
                "cannot read schema version from database at {}",
                path.display()
            )
        })?;
        if ver < 0 {
            anyhow::bail!("database schema version {ver} is negative");
        }
        if schema_refusal(ver, SCHEMA_VERSION, false).is_some() {
            return Err(MigrationAccessError::NewerSchema {
                observed: ver,
                supported: SCHEMA_VERSION,
            }
            .into());
        }
        limit_journal_size(&conn)?;
        Ok(Some(Db {
            conn,
            schema_mismatch: crate::db_migrate::detect_newer_schema(ver, SCHEMA_VERSION),
            startup_pruned_notifications: 0,
            _slot: None,
            memory_uri: None,
            immutable_read_only: false,
            _live: LiveHandle::new(),
        }))
    }

    /// Worktree paths whose repository association is missing, location is
    /// local, dispatch is inactive, and checkout folder is definitely absent.
    pub fn orphaned_worktree_rows(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT worktree FROM worktrees WHERE (repo_path IS NULL OR repo_path = '') AND (location IS NULL OR location = '' OR location = 'local') ORDER BY worktree",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut candidates = Vec::new();
        for row in rows {
            let worktree = row?;
            if !self.worktree_has_active_dispatch(&worktree)? && checkout_folder_absent(&worktree) {
                candidates.push(worktree);
            }
        }
        Ok(candidates)
    }

    /// Remove eligible worktree rows whose directories are absent. Eligibility
    /// is rechecked under the write transaction so a concurrent dispatch or
    /// repo-path repair preserves the row.
    pub fn remove_orphaned_worktree_rows(&self, worktrees: &[String]) -> Result<Vec<String>> {
        self.transaction_immediate(|db| {
            let mut removed = Vec::new();
            for worktree in worktrees {
                if !checkout_folder_absent(worktree)
                    || !db.worktree_repo_path_is_empty(worktree)?
                    || !db.worktree_location_is_local(worktree)?
                    || db.worktree_has_active_dispatch(worktree)?
                {
                    continue;
                }
                let count = db.conn().execute(
                    "DELETE FROM worktrees WHERE worktree = ?1 AND (repo_path IS NULL OR repo_path = '')",
                    [worktree],
                )?;
                if count > 0 {
                    removed.push(worktree.clone());
                }
            }
            Ok(removed)
        })
    }

    fn worktree_repo_path_is_empty(&self, worktree: &str) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "SELECT repo_path IS NULL OR repo_path = '' FROM worktrees WHERE worktree = ?1",
                [worktree],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    fn worktree_location_is_local(&self, worktree: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT location IS NULL OR location = '' OR location = 'local' FROM worktrees WHERE worktree = ?1",
            [worktree],
            |row| row.get(0),
        ).optional()?.unwrap_or(false))
    }

    fn worktree_has_active_dispatch(&self, worktree: &str) -> Result<bool> {
        let mut stmt = self
            .conn()
            .prepare("SELECT status FROM agent_dispatches WHERE worktree_path = ?1")?;
        let statuses = stmt.query_map([worktree], |row| row.get::<_, String>(0))?;
        for status in statuses {
            if crate::issue::AgentDispatchStatus::parse(&status?).is_active() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Connection accessor for sibling `impl Db` query modules (`conn` stays private).
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Raw connection for dependent crates' tests that inject SQL faults.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn conn_for_test(&self) -> &Connection {
        &self.conn
    }

    /// Mutable connection accessor for tests that install per-connection hooks
    /// (rusqlite 0.41's `busy_handler` takes `&mut self`).
    #[cfg(test)]
    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

/// The main database file behind `conn`, or `None` for an in-memory or
/// temporary database.
///
/// SQLite's narrow filename API returns the original native path bytes even
/// when the path is not UTF-8 or the database uses a UTF-16 schema encoding;
/// reading them directly also cannot be redirected by a shadowing table.
fn connection_file(conn: &Connection) -> Option<PathBuf> {
    // SAFETY: `conn` keeps the SQLite handle alive for this call, `c"main"` is
    // a valid NUL-terminated database name, and `sqlite3_db_filename` returns
    // either NULL or a connection-owned NUL-terminated filename that stays
    // valid until the connection closes. Copy it into an owned buffer before
    // releasing the connection borrow.
    let bytes = unsafe {
        let filename = rusqlite::ffi::sqlite3_db_filename(conn.handle(), c"main".as_ptr());
        if filename.is_null() {
            return None;
        }
        std::ffi::CStr::from_ptr(filename).to_bytes().to_vec()
    };
    if bytes.is_empty() {
        return None;
    }
    util::path_from_native_bytes(&bytes)
}

fn checkout_folder_absent(worktree: &str) -> bool {
    match std::path::Path::new(worktree).metadata() {
        Ok(metadata) => !metadata.is_dir(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// One row of the local merge queue (`[merge_queue]`, v22). Keyed by worktree;
/// `status` is one of queued/folding/verifying/landed/deferred/gate_failed/
/// agent_running/ready/needs_human.
/// `conflict_paths` is newline-joined when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeQueueRow {
    pub worktree: String,
    pub branch: String,
    pub target_branch: String,
    pub status: String,
    pub queued_at: i64,
    pub updated_at: i64,
    pub result_oid: Option<String>,
    pub conflict_paths: Option<String>,
    pub error_detail: Option<String>,
    /// The worktree's `location` descriptor (mirrored from `worktrees.location`
    /// at enqueue time): empty/`local` for an on-host worktree, or a small JSON
    /// ssh/provider blob. Lets the queue attribute a row to a host without a
    /// live git shell — the cross-host drain reads it to decide whether the
    /// branch tip must be fetched into the target store. See [`crate::remote`].
    pub location: String,
    /// How many agent-dispatch → re-fold cycles have been spent on this row.
    /// Persisted (v49) so `agent_max_attempts` is a budget for the branch, not
    /// for one invocation of the drain.
    pub agent_attempts: u32,
    /// Whether the recorded gate result ran in the sealed sandbox.
    pub isolated: bool,
}

impl MergeQueueRow {
    /// The typed headless capability reason encoded in a trusted agent hold, if any.
    pub fn headless_hold_code(&self) -> Option<crate::agent_task::HeadlessCapabilityCode> {
        if self.status != "agent_blocked" {
            return None;
        }
        self.error_detail
            .as_deref()
            .and_then(crate::agent_task::HeadlessCapabilityCode::from_hold_detail)
    }

    /// The human-readable portion of a typed headless hold detail, if any.
    pub fn headless_hold_reason(&self) -> Option<&str> {
        self.error_detail.as_deref().and_then(|detail| {
            self.headless_hold_code()?;
            detail
                .lines()
                .find(|line| !line.starts_with("[thegn-headless-hold:v1:"))
        })
    }

    /// The identity-drift reason encoded in this row's hold detail, if any.
    pub fn identity_drift(&self) -> Option<&str> {
        self.error_detail
            .as_deref()
            .and_then(crate::merge_identity_drift::drift_reason)
    }
}

impl serde::Serialize for MergeQueueRow {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut state = serializer.serialize_struct("MergeQueueRow", 16)?;
        state.serialize_field("worktree", &self.worktree)?;
        state.serialize_field("branch", &self.branch)?;
        state.serialize_field("target_branch", &self.target_branch)?;
        state.serialize_field("status", &self.status)?;
        state.serialize_field("queued_at", &self.queued_at)?;
        state.serialize_field("updated_at", &self.updated_at)?;
        state.serialize_field("result_oid", &self.result_oid)?;
        state.serialize_field("conflict_paths", &self.conflict_paths)?;
        state.serialize_field("error_detail", &self.error_detail)?;
        state.serialize_field("location", &self.location)?;
        state.serialize_field("agent_attempts", &self.agent_attempts)?;
        state.serialize_field("isolated", &self.isolated)?;
        let drift = self
            .identity_drift()
            .map(|reason| crate::merge_identity_drift::IdentityDrift { reason });
        state.serialize_field("identity_drift", &drift)?;
        let cleanup_retry =
            crate::merge_sweep::CleanupRetry::from_detail(self.error_detail.as_deref());
        state.serialize_field("cleanup_retry", &cleanup_retry)?;
        let cleanup_hold =
            crate::merge_sweep::CleanupHold::from_detail(self.error_detail.as_deref())
                .map(crate::merge_sweep::CleanupHold::id);
        state.serialize_field("cleanup_hold", &cleanup_hold)?;
        state.serialize_field("headless_hold_code", &self.headless_hold_code())?;
        state.end()
    }
}

/// One `pr_queue` row — a pull request thegn is shepherding on a forge.
///
/// Keyed by repo, provider/project identity and number rather than worktree,
/// because a queued PR need not have a local checkout. `status` is a
/// [`crate::pr_queue::PrqStatus`] word and `blocker` a [`crate::pr_queue::Blocker`] word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrQueueRow {
    /// Repo root plus provider/project identity and PR number; legacy rows may be unbound.
    pub key: String,
    pub repo_root: String,
    pub number: u64,
    /// The worktree this entry was queued from. `None` for a PR with no local
    /// checkout — the driver reports that as needing a human rather than
    /// silently skipping the row, since an agent has nowhere to work.
    pub worktree: Option<String>,
    pub branch: String,
    pub base_branch: String,
    /// Which forge owns it (`github` today; the seam is a trait).
    pub forge: String,
    /// Canonical PR URL observed when the row was queued. Legacy rows are unbound.
    pub pr_url: Option<String>,
    pub forge_host: Option<String>,
    pub project: Option<String>,
    pub checkout_gen: i64,
    pub status: String,
    /// The classified blocker word, or `None` before the first refresh.
    pub blocker: Option<String>,
    /// Human-readable detail for the current status (failing checks, an error).
    pub detail: Option<String>,
    pub agent_attempts: u32,
    /// Head OID whose bounded automatic CI rerun was reserved. Cleared only
    /// when `last_head_oid` changes; provider errors keep the allowance spent.
    pub ci_rerun_head: Option<String>,
    /// The head commit thegn last observed. A change it did not cause means a
    /// teammate pushed — see [`crate::pr_queue::foreign_push`].
    pub last_head_oid: Option<String>,
    /// Why the last PR-agent dispatch was refused, typed. Recorded for one
    /// observed head (`admission_refusal_head`) and cleared when the head
    /// moves, when an agent is admitted, and on re-queue/rebind. A pre-v117
    /// row — and a row that was never refused — reads `None`.
    pub admission_refusal: Option<crate::pr_queue::AgentAdmissionRefusal>,
    /// The head OID `admission_refusal` describes. Internal bookkeeping for the
    /// clear-on-head-change rule, not part of the row's rendered surface.
    pub admission_refusal_head: Option<String>,
    pub queued_at: i64,
    pub updated_at: i64,
}

/// New binding selected by an explicit PR queue rebind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRebind {
    pub worktree: Option<String>,
    pub branch: String,
    pub base_branch: String,
    pub forge: String,
    pub pr_url: String,
}

impl PrQueueRow {
    /// The typed headless capability reason encoded in a PR-agent hold.
    pub fn headless_hold_code(&self) -> Option<crate::agent_task::HeadlessCapabilityCode> {
        if !matches!(self.status.as_str(), "blocked_ci" | "blocked_conflict") {
            return None;
        }
        matches!(
            self.admission_refusal.as_ref(),
            Some(crate::pr_queue::AgentAdmissionRefusal::UnsupportedHeadlessPlatform { .. })
        )
        .then_some(crate::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform)
    }

    /// The human-readable portion of a typed headless capability hold.
    pub fn headless_hold_reason(&self) -> Option<&str> {
        self.detail.as_deref().and_then(|detail| {
            self.headless_hold_code()?;
            Some(detail)
        })
    }

    /// The primary key for a repo + provider/project + PR number.
    pub fn make_key(
        repo_root: &str,
        forge: &str,
        identity: Option<&crate::forge::model::ForgeRepoIdentity>,
        number: u64,
    ) -> String {
        if let Some(identity) = identity {
            let host = identity.host.to_ascii_lowercase();
            let path = identity.path.to_ascii_lowercase();
            format!("{repo_root}#{forge}:{host}/{path}#{number}")
        } else {
            format!("{repo_root}#{number}")
        }
    }
}

impl serde::Serialize for PrQueueRow {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;

        let mut state = serializer.serialize_struct("PrQueueRow", 21)?;
        state.serialize_field("key", &self.key)?;
        state.serialize_field("repo_root", &self.repo_root)?;
        state.serialize_field("number", &self.number)?;
        state.serialize_field("worktree", &self.worktree)?;
        state.serialize_field("branch", &self.branch)?;
        state.serialize_field("base_branch", &self.base_branch)?;
        state.serialize_field("forge", &self.forge)?;
        state.serialize_field("pr_url", &self.pr_url)?;
        state.serialize_field("forge_host", &self.forge_host)?;
        state.serialize_field("project", &self.project)?;
        state.serialize_field("checkout_gen", &self.checkout_gen)?;
        state.serialize_field("status", &self.status)?;
        state.serialize_field("blocker", &self.blocker)?;
        state.serialize_field("detail", &self.detail)?;
        state.serialize_field("agent_attempts", &self.agent_attempts)?;
        state.serialize_field("ci_rerun_head", &self.ci_rerun_head)?;
        state.serialize_field("last_head_oid", &self.last_head_oid)?;
        state.serialize_field("admission_refusal", &self.admission_refusal)?;
        state.serialize_field("queued_at", &self.queued_at)?;
        state.serialize_field("updated_at", &self.updated_at)?;
        state.serialize_field("headless_hold_code", &self.headless_hold_code())?;
        state.end()
    }
}

// Share/forward resurrection rows live in `models` (size-capped file); the
// `crate::db::{ShareRow, ForwardRow}` paths stay valid via this re-export.
pub use crate::db_dispatch::DispatchAdmissionDecision;
pub use crate::db_dispatch::PlainAdmission;
pub use crate::db_dispatch::ResumeDispatchConflict;
pub use crate::db_dispatch::StageLaunchIntent;
pub use crate::db_dispatch::{DispatchNoteQuotaExceeded, NoteQuotaKind};
pub use crate::db_dispatch::{DispatchOverride, FORCE_REASON_MAX_CHARS};
pub use crate::db_dispatch::{
    DispatchTransitionConflict, DoneEvidenceChanged, DoneFence, LeadLeaseConflict, LeadProof,
    MissingDispatch, ReportRunChanged, set_status_transition_allowed,
};
pub use crate::db_dispatch::{
    LeaseInputError, MAX_LEASE_TTL_SECS, MIN_LEASE_TTL_SECS, ParentDispatchConflict,
    ParentEdgeReason, check_parent_stage,
};
pub use crate::db_notification::RosterActiveCeiling;
pub use crate::models::{ForwardRow, ShareRow};

/// One pre-provisioned spare in the warm pool (`pool_spares`). A spare is created
/// generically (not bound to a worktree), fully provisioned + checkpointed, then
/// `claiming` during handoff and `claimed` after publication. Claimed rows bind
/// via `worktrees.provider_sandbox_id`. Quarantined spares are never claimed or
/// counted and are left for the operator (no automatic destroy).
#[derive(Debug, Clone)]
pub struct PoolSpare {
    pub sandbox_name: String,
    pub repo_path: String,
    pub env_name: String,
    /// `"provisioning"` | `"ready"` | `"claiming"` | `"claimed"` | `"quarantined"`.
    pub state: String,
    /// The recorded cause when `state` is `"quarantined"`.
    pub quarantine_reason: Option<String>,
    pub checkpoint_id: Option<String>,
    pub lock_hash: Option<String>,
    /// Canonical `provider:owner:resource` scope. Missing on legacy rows.
    pub provider_scope: Option<String>,
    /// Unique provisioning attempt. Missing on legacy rows.
    pub attempt_id: Option<String>,
    /// Provider resource generation authorized by this row.
    pub resource_generation: Option<i64>,
    /// Optimistic concurrency version; legacy rows have no generation authority.
    pub row_version: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

pub(crate) fn db_path() -> PathBuf {
    util::xdg_state_home().join("thegn/thegn.db")
}

/// Prevent test builds from writing through an opener to the user's live
/// XDG state database. `test-utils` is enabled for dependent host and svc test
/// binaries, including host integration tests.
///
/// Every build without a release stamp is also refused, as an error, a database
/// under a state root marked as an installed instance's (THE-4035). `main`
/// refuses the ambient root earlier; this covers explicit paths.
#[inline]
fn refuse_real_state_write(path: &Path) -> Result<()> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut existing = absolute.as_path();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }
    let mut resolved = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for component in suffix.iter().rev() {
        resolved.push(component);
    }
    for candidate in [absolute.as_path(), resolved.as_path()] {
        for ancestor in candidate.ancestors() {
            if crate::instance::root_marker(ancestor).is_some() {
                crate::instance::check_state_root(ancestor, crate::instance::RELEASE_STAMPED)
                    .map_err(anyhow::Error::msg)?;
            }
        }
    }
    #[cfg(any(test, feature = "test-utils"))]
    {
        let ambient = crate::testenv::ambient_state_roots();
        assert!(
            !crate::testenv::is_real_state_path(path, &util::home(), ambient),
            "THE-744: refusing test write to real state path {}",
            path.display()
        );
    }
    Ok(())
}

/// Return the normalized shared path when `candidate` names, or might name,
/// the canonical state DB. `None` means the candidate is proven distinct.
///
/// This check runs after SQLite has opened the candidate, so both lexical
/// aliases and filesystem aliases (symlinks and hard links) have concrete file
/// identities. Ambiguous identity-resolution failures fail closed as shared
/// state; the explicit-path exemption is granted only when distinctness can
/// actually be established.
fn canonical_shared_database(candidate: &Path) -> Option<PathBuf> {
    let shared = db_path();
    let normalized_shared = std::fs::canonicalize(&shared).unwrap_or_else(|_| shared.clone());

    if candidate == shared {
        return Some(normalized_shared);
    }

    match same_file::is_same_file(candidate, &shared) {
        Ok(true) => Some(normalized_shared),
        Ok(false) => None,
        // The opened candidate cannot alias a canonical path which does not
        // exist. This is the other positively-proven-distinct case.
        Err(_)
            if std::fs::metadata(candidate).is_ok()
                && std::fs::metadata(&shared)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            None
        }
        // `candidate` was just opened, so any other result is a race or an
        // access failure. Do not turn uncertainty into migration authority.
        Err(_) => Some(normalized_shared),
    }
}

/// How [`Db::init`] treats a connection, decided from the on-disk
/// `user_version`. `Fast` (on-disk >= [`SCHEMA_VERSION`]) skips the
/// schema batch, migrations, and startup prunes entirely — safe because
/// the version is stamped only after a full init completes *and* the
/// schema is purely additive (`IF NOT EXISTS` DDL + idempotent ALTER
/// probes), so an older binary's named-column reads/writes are unaffected
/// by columns it doesn't know. Only `on_disk < current` (fresh or genuinely
/// stale) takes `Full` — a migration is due only then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenMode {
    Fast,
    Full,
}

/// Pure decision for the open fast path (unit-tested exhaustively).
/// `on_disk >= current` is Fast: the schema is additive by construction, so
/// an older binary's named-column reads/writes are unaffected by columns it
/// doesn't know. Only `on_disk < current` (fresh or genuinely stale) takes
/// Full — a migration is due then.
pub(crate) fn open_mode(on_disk: i64, current: i64) -> OpenMode {
    if on_disk >= current {
        OpenMode::Fast
    } else {
        OpenMode::Full
    }
}

/// The current session marker (the repo path the host runs against, or "default"
/// when unset). Recorded on worktree rows; the native host keys workspaces by
/// repo path, so this is a coarse fallback only.
pub fn session() -> String {
    std::env::var("THEGN_SESSION").unwrap_or_else(|_| "default".into())
}

/// The canonical identity of the shared database file, used as the schema-lease
/// key — memoized, because `canonicalize` resolves and `stat`s every path
/// component and [`Db::open`] has 401 call sites.
///
/// **Keyed by the requested path, not process-global.** One process routinely
/// opens several databases: every test that isolates `XDG_STATE_HOME` gets its
/// own, and they share a process under `cargo test`. A single `OnceLock` would
/// hand the first database's canonical path to every later one and silently key
/// their schema leases together.
///
/// **Only a successful canonicalization is cached.** On a fresh install the file
/// does not exist yet, `canonicalize` fails, and we fall back to the
/// uncanonicalized path; caching *that* would pin a non-canonical key, so a
/// symlinked state directory would key its schema lease differently before and
/// after the DB was created.
fn shared_db_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::sync::{Mutex, OnceLock};
    static SHARED: OnceLock<
        Mutex<std::collections::HashMap<std::path::PathBuf, std::path::PathBuf>>,
    > = OnceLock::new();
    let cache = SHARED.get_or_init(Mutex::default);
    // A poisoned lock is not worth failing an open over: fall through and pay
    // the `canonicalize`, which is what this whole function is avoiding.
    if let Ok(seen) = cache.lock()
        && let Some(hit) = seen.get(path)
    {
        return hit.clone();
    }
    match std::fs::canonicalize(path) {
        Ok(canonical) => {
            if let Ok(mut seen) = cache.lock() {
                // Bounded in practice by the number of distinct state dirs a
                // process opens: one in production, one per isolated test.
                seen.insert(path.to_path_buf(), canonical.clone());
            }
            canonical
        }
        // Deliberately uncached: see above.
        Err(_) => path.to_path_buf(),
    }
}

/// Run SQLite's `quick_check` on `conn` and refuse a corrupt database with the
/// recovery guidance. This is the uncached scan: callers decide whether to
/// memoize it.
fn check_integrity(conn: &Connection, file: &Path) -> Result<()> {
    #[cfg(test)]
    db_open_memo::count_integrity_check();
    let verdict: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .with_context(|| format!("check state database integrity at {}", file.display()))?;
    if verdict != "ok" {
        anyhow::bail!(
            "state database at {} is corrupt (quick_check: {verdict}); preserve it and restore a verified pre-migration backup from the same directory. See docs/help/upgrading-and-uninstalling.md",
            file.display()
        );
    }
    Ok(())
}

fn add_open_context(error: anyhow::Error, path: &Path) -> anyhow::Error {
    // These errors already carry the exact refusal and remedy. Wrapping them
    // would make ordinary `Display` show only generic open guidance and hide
    // instructions such as the migration grant or `thegn daemon stop`.
    if error.downcast_ref::<MigrationAccessError>().is_some() {
        return error;
    }
    let sqlite = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<rusqlite::Error>());
    let io = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>());
    let remedy = if io.is_some_and(|cause| cause.kind() == std::io::ErrorKind::PermissionDenied) {
        "Make the state directory and database writable, then retry."
    } else {
        match sqlite {
            Some(rusqlite::Error::SqliteFailure(code, _)) => match code.code {
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => {
                    "Close the process holding the database lock and retry."
                }
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase => {
                    "The database is corrupt or is not a SQLite database. Preserve it and restore a verified pre-migration backup. See docs/help/upgrading-and-uninstalling.md."
                }
                rusqlite::ErrorCode::ReadOnly => {
                    "Make the state directory and database writable, then retry."
                }
                rusqlite::ErrorCode::CannotOpen | rusqlite::ErrorCode::PermissionDenied => {
                    "Check that the state directory is writable and the database path is accessible."
                }
                rusqlite::ErrorCode::DiskFull => "Free disk space, then retry.",
                _ => "See docs/help/upgrading-and-uninstalling.md for recovery steps.",
            },
            _ => "See docs/help/upgrading-and-uninstalling.md for recovery steps.",
        }
    };
    let context = format!(
        "could not open state database at {}: {error}. {remedy}",
        path.display()
    );
    error.context(context)
}

impl Db {
    #[track_caller]
    pub fn open() -> Result<Db> {
        crate::db_open_stats::note_attempt(std::panic::Location::caller());
        // Timed for the loop-thread open counter (THE-179). Only opens on the
        // render/input thread are recorded — those are the ones that can freeze
        // a frame, since SQLite's `busy_timeout` here is 5 SECONDS. Off the loop
        // this is one `Instant::now()` pair and a thread-id compare; in a
        // process that never marked a loop thread it is the compare alone.
        let started = std::time::Instant::now();
        let slot = crate::db_conn_gate::acquire();
        let out = Self::open_timed().map(|mut db| {
            db._slot = slot;
            db
        });
        crate::db_open_stats::record_open(
            started.elapsed().as_micros() as u64,
            std::panic::Location::caller(),
        );
        out
    }

    fn open_timed() -> Result<Db> {
        let path = db_path();
        refuse_real_state_write(&path)?;
        // NOT memoized. Skipping this after the first open would save about four
        // syscalls and cost correctness twice over: one process opens many state
        // dirs (every test that isolates `XDG_STATE_HOME`), and a state dir
        // removed underneath a running thegn would stop being recreated.
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|error| add_open_context(error.into(), &path))?;
            // Owner-only (0700) on the state dir + 0600 on the DB file below:
            // thegn.db holds some live bearer credentials (iroh pair secrets)
            // sent verbatim, plus per-repo history — it must not be
            // world-readable under a lax umask. Best-effort, matching the
            // secret-file writes elsewhere (sandbox/vpn/share). (THE-66 moved the
            // Kaneo device-flow token OUT of the DB into the broker; the
            // `kaneo_auth` row now holds only a `file:`/`env:` SecretRef.)
            let _ = crate::fsperm::restrict_dir_to_owner(dir); // best-effort: hardening: a failed chmod must never block DB open
        }
        let busy_timeout = std::time::Duration::from_millis(5000);
        let conn = Self::open_connection(&path, busy_timeout)
            .map_err(|error| add_open_context(error, &path))?;
        let shared = shared_db_path(&path);
        let mut db = Self::init_shared(conn, &shared, &path, busy_timeout)
            .map_err(|error| add_open_context(error, &path))?;
        restrict_database_files_to_owner(&path);
        // The common fast-path init (user_version already current) skips the
        // startup prunes so a plain open takes NO write lock. Run them once
        // per process here. A skip under write contention still consumes this
        // once, so only a later process retries the prune. The semantic sweep
        // starts only in processes that opted in (the compositor and daemon),
        // so a short CLI never leaves a second SQLite connection open at exit.
        // (A full init also prunes inline; the overlap on the first open after
        // a migration is an idempotent no-op.)
        // Every handle reports the process's count: a command's own handle is
        // rarely the first, since loading the configuration opens one before.
        static PRUNED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        if db.schema_mismatch.is_none() {
            let pruned_notifications = *PRUNED.get_or_init(|| {
                let pruned = db.startup_pruned_notifications + db.startup_prune();
                if SEMANTIC_SWEEP_PATH.set(path.clone()).is_err() {
                    tracing::debug!("semantic sweep database path was already recorded");
                }
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                maybe_start_semantic_sweep();
                pruned
            });
            db.startup_pruned_notifications =
                db.startup_pruned_notifications.max(pruned_notifications);
        }
        Ok(db)
    }

    /// An isolated in-memory DB (tests): same schema/migration, no file.
    pub fn open_memory() -> Result<Db> {
        let nonce = MEMORY_DB_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let uri = format!("file:thegn-memory-{nonce}?mode=memory&cache=shared");
        let conn = Connection::open_with_flags(
            &uri,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut db = Self::init(conn)?;
        db.memory_uri = Some(uri);
        Ok(db)
    }

    /// Open at an explicit path: exercises the real file-backed `open()` path
    /// (dir creation + on-disk connection + migration) without mutating the
    /// process-global `XDG_STATE_HOME`. Used by tests and by host integration
    /// tests across the workspace, hence `pub`.
    #[track_caller]
    pub fn open_at(path: &std::path::Path) -> Result<Db> {
        Self::open_at_with_busy_timeout(path, std::time::Duration::from_millis(5000))
    }

    /// Open a file-backed database with a caller-bounded SQLite busy timeout.
    /// This is used by deadline-sensitive background work such as lease renewal.
    #[track_caller]
    pub fn open_at_with_busy_timeout(
        path: &std::path::Path,
        busy_timeout: std::time::Duration,
    ) -> Result<Db> {
        crate::db_open_stats::note_attempt(std::panic::Location::caller());
        refuse_real_state_write(path)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|error| add_open_context(error.into(), path))?;
            let _ = crate::fsperm::restrict_dir_to_owner(dir);
        }
        let conn = Self::open_connection(path, busy_timeout)
            .map_err(|error| add_open_context(error, path))?;
        if let Some(shared) = canonical_shared_database(path) {
            let db = Self::init_shared(conn, &shared, path, busy_timeout)
                .map_err(|error| add_open_context(error, path))?;
            restrict_database_files_to_owner(path);
            Ok(db)
        } else {
            let db = Self::init_with(
                conn,
                schema_downgrade_allowed(),
                None,
                Some(path),
                busy_timeout,
            )
            .map_err(|error| add_open_context(error, path))?;
            restrict_database_files_to_owner(path);
            Ok(db)
        }
    }

    /// SQLite's `data_version` for this connection: it differs between two
    /// reads exactly when ANOTHER connection (another process, or another
    /// handle in this one) committed in between. Its own commits never move it.
    /// A cheap change signal for a reader that must notice other writers
    /// without scanning tables (the daemon's DB-backed view topics).
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn()
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    /// File path used by the merge drain's lease heartbeat to open its own connection.
    pub fn file_path(&self) -> Option<PathBuf> {
        connection_file(self.conn())
    }

    /// Open the canonical state DB for one explicitly cataloged operation,
    /// without creating it and without running initialization, migrations,
    /// startup pruning, journal pragmas, or a `user_version` write.
    ///
    /// `None` means the database does not exist yet. Callers which support
    /// first-run bootstrap must make that separate, migration-authorized choice
    /// before retrying this compatibility-only opener.
    pub fn open_compatible(operation: SchemaOperation) -> Result<Option<CompatibleDb>> {
        Self::open_compatible_at(&db_path(), operation)
    }

    /// Explicit-path form of [`Self::open_compatible`], used by the
    /// compatibility matrix and by callers operating on a named state file.
    #[track_caller]
    pub fn open_compatible_at(
        path: &std::path::Path,
        operation: SchemaOperation,
    ) -> Result<Option<CompatibleDb>> {
        crate::db_open_stats::note_attempt(std::panic::Location::caller());
        if operation.access() == SchemaRequirementAccess::ReadWrite {
            refuse_real_state_write(path)?;
        }
        // `None` is reserved for a missing file: callers bootstrap on it.
        if !Self::read_only_file_exists(path)? {
            return Ok(None);
        }

        // Normalize aliases onto the same lease used by the canonical
        // migration path. A proven-distinct explicit DB gets its own sibling
        // lease, which also makes the race behavior testable without touching
        // real user state.
        let database = canonical_shared_database(path)
            .unwrap_or_else(|| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        let lease_path = schema_lock_path(&database);
        let lease = if operation.access() == SchemaRequirementAccess::Read {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lease_path)
            {
                Ok(lease) => Some(lease),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "open existing schema lease {}: {error}",
                        lease_path.display()
                    ));
                }
            }
        } else {
            Some(open_schema_lock(&database)?)
        };
        if let Some(lease) = lease.as_ref() {
            try_shared_lock(lease, &database)?;
        }

        if operation.access() == SchemaRequirementAccess::ReadWrite {
            restrict_database_files_to_owner(path);
        }
        let flags = match operation.access() {
            SchemaRequirementAccess::Read => rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            SchemaRequirementAccess::ReadWrite => rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        } | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;

        // Re-read only after joining the lease: if a controller won the race,
        // this observes its completed stamp; if we won, the controller cannot
        // advance the shape until the returned handle is dropped.
        let observed = query_user_version(&conn)?;
        if schema_refusal(observed, SCHEMA_VERSION, false).is_some() {
            return Err(MigrationAccessError::NewerSchema {
                observed,
                supported: SCHEMA_VERSION,
            }
            .into());
        }
        validate_schema_operation(&conn, operation, observed)?;
        if operation.access() == SchemaRequirementAccess::ReadWrite {
            limit_journal_size(&conn)?;
        }

        Ok(Some(CompatibleDb {
            db: Db {
                conn,
                schema_mismatch: None,
                startup_pruned_notifications: 0,
                _live: LiveHandle::new(),
                _slot: None,
                memory_uri: None,
                immutable_read_only: false,
            },
            operation,
            _schema_lease: lease,
        }))
    }

    /// Open an existing DB read-only while participating in its WAL locking.
    ///
    /// Unlike [`Self::open_read_only_at`], this may use existing WAL/SHM
    /// sidecars so a real migration preflight sees the latest target rows. It
    /// still performs no schema initialization, migration, or startup prune.
    #[track_caller]
    pub fn open_read_only_wal_at(path: &std::path::Path) -> Result<Option<Db>> {
        crate::db_open_stats::note_attempt(std::panic::Location::caller());
        if !Self::read_only_file_exists(path)? {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        let ver = query_user_version(&conn).with_context(|| {
            format!(
                "cannot read schema version from read-only database at {}",
                path.display()
            )
        })?;
        Ok(Some(Db {
            conn,
            schema_mismatch: crate::db_migrate::detect_newer_schema(ver, SCHEMA_VERSION),
            startup_pruned_notifications: 0,
            _live: LiveHandle::new(),
            _slot: None,
            memory_uri: None,
            immutable_read_only: false,
        }))
    }

    /// Open an existing state DB without creating, migrating, pruning, or
    /// changing its journal mode. This is the only safe opener for commands
    /// whose dry-run contract is strictly read-only. An absent file is
    /// represented as `None` so callers can inspect an empty, not-yet-created
    /// target without manufacturing a database.
    #[track_caller]
    pub fn open_read_only_at(path: &std::path::Path) -> Result<Option<Db>> {
        crate::db_open_stats::note_attempt(std::panic::Location::caller());
        if !Self::read_only_file_exists(path)? {
            return Ok(None);
        }
        // A plain read-only open of a WAL-mode database is still allowed to
        // create `-wal`/`-shm` sidecars. `immutable=1` is SQLite's explicit
        // no-write/no-lock URI mode, which is required by dry-run callers.
        let uri = util::immutable_sqlite_uri(&path.canonicalize()?);
        let conn = Connection::open_with_flags(
            uri,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        let ver = query_user_version(&conn).with_context(|| {
            format!(
                "cannot read schema version from read-only database at {}",
                path.display()
            )
        })?;
        Ok(Some(Db {
            conn,
            schema_mismatch: crate::db_migrate::detect_newer_schema(ver, SCHEMA_VERSION),
            startup_pruned_notifications: 0,
            _live: LiveHandle::new(),
            _slot: None,
            memory_uri: None,
            immutable_read_only: true,
        }))
    }

    /// Open the current contents of an existing state DB without writing it.
    ///
    /// Immutable mode ignores the WAL. A non-empty WAL is therefore read
    /// through [`Self::open_read_only_wal_at`] when its shared-memory index
    /// exists; a non-empty WAL without that index is refused. Neither path
    /// creates a file or writes the main database.
    pub fn open_read_only_current_at(path: &std::path::Path) -> Result<Option<Db>> {
        use anyhow::Context as _;

        if !Self::read_only_file_exists(path)? {
            return Ok(None);
        }
        let wal = wal_sidecar(path);
        match std::fs::metadata(&wal) {
            Ok(metadata) if metadata.len() > 0 => {
                let shm = shm_sidecar(path);
                match std::fs::metadata(&shm) {
                    Ok(_) => Self::open_read_only_wal_at(path).with_context(|| {
                        format!(
                            "open state database read-only with its write-ahead log at {}",
                            path.display()
                        )
                    }),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Err(ReadOnlyOpenError::WalWithoutIndex {
                            path: path.to_path_buf(),
                        }
                        .into())
                    }
                    Err(error) => Err(error).with_context(|| {
                        format!(
                            "inspect state database shared-memory index at {}",
                            shm.display()
                        )
                    }),
                }
            }
            Ok(_) => Self::open_read_only_at(path)
                .with_context(|| format!("open state database read-only at {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Self::open_read_only_at(path)
                    .with_context(|| format!("open state database read-only at {}", path.display()))
            }
            Err(error) => Err(error).with_context(|| {
                format!(
                    "inspect state database write-ahead log at {}",
                    wal.display()
                )
            }),
        }
    }

    /// Read-only counterpart to [`Db::open`] for dry-run command paths.
    #[track_caller]
    pub fn open_read_only() -> Result<Option<Db>> {
        Self::open_read_only_at(&db_path())
    }

    /// Run an uncached `quick_check` on this connection. Diagnostic and
    /// maintenance commands call this after opening, because the per-process
    /// memo used by ordinary opens never applies to them. It only reads.
    pub fn verify_integrity(&self, file: &std::path::Path) -> Result<()> {
        check_integrity(&self.conn, file)
    }

    /// Read the current state DB without creating, migrating, pruning, or
    /// changing its journal mode.
    #[track_caller]
    pub fn open_read_only_current() -> Result<Option<Db>> {
        Self::open_read_only_current_at(&db_path())
    }

    /// Open a state DB read-only when it was written by a newer build. The
    /// initial connection is only used to read `user_version`; reopening with
    /// read-only flags prevents callers from mutating columns this build does
    /// not understand after the tolerant open succeeds.
    fn open_connection(
        path: &std::path::Path,
        busy_timeout: std::time::Duration,
    ) -> Result<Connection> {
        restrict_database_files_to_owner(path);
        let conn = Connection::open(path)?;
        conn.busy_timeout(busy_timeout)?;
        let ver = query_user_version(&conn).with_context(|| {
            format!(
                "cannot read schema version from database at {}",
                path.display()
            )
        })?;
        if ver > SCHEMA_VERSION {
            drop(conn);
            return Ok(Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?);
        }
        Ok(conn)
    }

    /// Apply pragmas, migration, and schema to a fresh connection.
    fn init(conn: Connection) -> Result<Db> {
        let file = conn.path().map(PathBuf::from);
        Self::init_with(
            conn,
            schema_downgrade_allowed(),
            None,
            file.as_deref(),
            std::time::Duration::from_millis(5000),
        )
    }

    fn init_shared(
        conn: Connection,
        path: &Path,
        file: &Path,
        busy_timeout: std::time::Duration,
    ) -> Result<Db> {
        Self::init_with(
            conn,
            schema_downgrade_allowed(),
            Some(path),
            Some(file),
            busy_timeout,
        )
    }

    /// Open at an explicit path, tolerating a newer on-disk schema (read-only)
    /// instead of refusing it — the programmatic form of the
    /// [`ALLOW_OLD_BUILD_ENV`] escape hatch, so the tolerant branch is
    /// reachable (and testable) without mutating process-global environment.
    pub fn open_at_allowing_older_build(path: &std::path::Path) -> Result<Db> {
        refuse_real_state_write(path)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|error| add_open_context(error.into(), path))?;
            let _ = crate::fsperm::restrict_dir_to_owner(dir); // best-effort: hardening: a failed chmod must never block DB open
        }
        let busy_timeout = std::time::Duration::from_millis(5000);
        let conn = Self::open_connection(path, busy_timeout)
            .map_err(|error| add_open_context(error, path))?;
        let shared = canonical_shared_database(path);
        let db = Self::init_with(conn, true, shared.as_deref(), Some(path), busy_timeout)
            .map_err(|error| add_open_context(error, path))?;
        restrict_database_files_to_owner(path);
        Ok(db)
    }

    fn init_with(
        conn: Connection,
        allow_downgrade: bool,
        shared_path: Option<&Path>,
        filesystem_path: Option<&Path>,
        busy_timeout: std::time::Duration,
    ) -> Result<Db> {
        conn.busy_timeout(busy_timeout)?;
        let initial_ver = query_user_version(&conn).with_context(|| {
            format!(
                "cannot read state database schema version at {}",
                filesystem_path.map_or_else(|| "<memory>".to_string(), |p| p.display().to_string())
            )
        })?;
        // The returned exclusive guard (when any) stays in scope until the
        // final `user_version` stamp and every gated migration are complete.
        // Fast/current opens retain a process-lifetime shared lease instead.
        let schema_access = if let Some(path) = shared_path {
            prepare_schema_access(&conn, path, initial_ver).map_err(|error| {
                // Only a refused (non-overridden) newer schema is reported as
                // `NewerSchema`. Under the downgrade override, a lock or I/O
                // failure must surface as itself: mapping it to the refusal
                // would tell the operator to set the override they already set.
                if schema_refusal(initial_ver, SCHEMA_VERSION, allow_downgrade).is_some() {
                    MigrationAccessError::NewerSchema {
                        observed: initial_ver,
                        supported: SCHEMA_VERSION,
                    }
                    .into()
                } else {
                    error
                }
            })?
        } else {
            SchemaAccess {
                version: initial_ver,
                _migration: None,
            }
        };
        let ver = schema_access.version;
        let mut migration_guard = schema_access._migration;

        if ver < 0 {
            anyhow::bail!(
                "state database has invalid negative schema version {ver}; preserve the database and investigate before retrying"
            );
        }

        // Schema-shape probes and `quick_check` are each memoized per
        // `VerificationKey` (freshly resolved identity of the opened file + schema
        // version + schema cookie), once per process. The key comes from the opened
        // path, never the cached lease path, so a retargeted alias cannot borrow the
        // previous file's memo. Full-init and migration opens, unshared paths and
        // files without a reliable identity have no key and are checked on every
        // open. In-place page corruption that leaves the schema cookie unchanged is
        // detected by the next process (deliberate: THE-4144; quick_check reads
        // every page and Db::open is called on hot paths).
        let verification_key = if open_mode(ver, SCHEMA_VERSION) == OpenMode::Fast
            && ver == SCHEMA_VERSION
            && shared_path.is_some()
        {
            let schema_cookie: i64 =
                conn.query_row("PRAGMA schema_version", [], |row| row.get(0))?;
            filesystem_path
                .filter(|file| !file.as_os_str().is_empty())
                .and_then(|file| {
                    db_open_memo::VerificationKey::for_path(file, SCHEMA_VERSION, schema_cookie)
                })
        } else {
            None
        };
        let schema_verified = verification_key
            .as_ref()
            .is_some_and(db_open_memo::is_verified);

        if let Some(file) = filesystem_path.filter(|file| !file.as_os_str().is_empty()) {
            let metadata = std::fs::metadata(file).with_context(|| {
                format!(
                    "inspect state database file {} before initialization",
                    file.display()
                )
            })?;
            if metadata.len() > 0 {
                match &verification_key {
                    Some(key) => db_open_memo::verify_integrity_once(key, || {
                        check_integrity(&conn, file)?;
                        // Memoize only if the path still names the identity that
                        // was keyed before the scan.
                        Ok(db_open_memo::VerificationKey::for_path(
                            file,
                            SCHEMA_VERSION,
                            key.schema_cookie(),
                        )
                        .as_ref()
                            == Some(key))
                    })?,
                    None => check_integrity(&conn, file)?,
                }
            }
            if ver == 0 && metadata.len() > 0 {
                let has_application_tables: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%')",
                    [],
                    |row| row.get(0),
                )?;
                if has_application_tables {
                    anyhow::bail!(
                        "state database at {} contains tables but has schema version 0; refusing to initialize it as fresh because that could discard existing state",
                        file.display()
                    );
                }
            }
        }

        // A newer DB is opened read-only. In particular, do not change its
        // journal mode or run the startup prune: those are writes even though
        // the schema/migration ladder is being skipped.
        if ver > SCHEMA_VERSION {
            // One actionable error, not a warning repeated per open. The old
            // behaviour (warn + carry on read-only) is what let a v57 runtime
            // drive a v62 roster; it survives only behind the explicit
            // `ALLOW_OLD_BUILD_ENV` override, which still warns exactly once.
            if schema_refusal(ver, SCHEMA_VERSION, allow_downgrade).is_some() {
                return Err(MigrationAccessError::NewerSchema {
                    observed: ver,
                    supported: SCHEMA_VERSION,
                }
                .into());
            }
            static MISMATCH_WARNED: std::sync::Once = std::sync::Once::new();
            MISMATCH_WARNED.call_once(|| {
                tracing::warn!(
                    target: "thegn::db",
                    on_disk = ver,
                    build = SCHEMA_VERSION,
                    override_env = ALLOW_OLD_BUILD_ENV,
                    "database schema v{ver} is newer than this build (v{SCHEMA_VERSION}); \
                     running anyway because {ALLOW_OLD_BUILD_ENV} is set — data written by \
                     the newer build is invisible to this one"
                );
            });
            return Ok(Db {
                conn,
                schema_mismatch: Some(ver),
                startup_pruned_notifications: 0,
                _live: LiveHandle::new(),
                _slot: None,
                memory_uri: None,
                immutable_read_only: false,
            });
        }

        if ver == 0 {
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }
        if !schema_verified {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        limit_journal_size(&conn)?;
        // WAL + synchronous=NORMAL: commits stop fsyncing the WAL (only
        // checkpoints sync). Cold-start schema creation alone was ~25 serial
        // fsyncs (~130ms of the launch budget) under the FULL default. The DB
        // is a cache/resurrection layer — git is the source of truth — so
        // NORMAL's failure mode (an OS crash may drop the last commits, never
        // corrupt) is the right trade.
        conn.pragma_update(None, "synchronous", "NORMAL")?;

        // Migrate. v2→v3 collapses the per-repo-session model into one session
        // where each repo/worktree is a tab, so `workspaces` is re-keyed by
        // repo_path (was session_name) and `worktrees.session_name` becomes the
        // single UI session. Neither has a faithful transform — drop and
        // recreate. The `repos` recents history is preserved (it's the only
        // irreplaceable data); git + live tabs re-discover everything else.
        // Fast path: `user_version` is stamped at the END of a full init
        // (see below), so `on_disk >= current` PROVES the whole schema batch +
        // every migration completed — the ALTER probes, the DDL transaction,
        // the migrate_vNN passes, and the prunes are all no-ops that would
        // still take the WAL write lock. Skip them. A newer-schema DB
        // (different branch sharing this file) is tolerated: the schema is
        // purely additive, so reads/writes on named columns are unaffected.
        // Only `on_disk < current` (fresh or genuinely stale) takes the full
        // path with its migrations.
        if open_mode(ver, SCHEMA_VERSION) == OpenMode::Fast {
            if ver == SCHEMA_VERSION {
                let verify_schema = || -> Result<()> {
                    #[cfg(test)]
                    db_open_memo::count_verification();
                    crate::db_migrate::verify_v69_schema(&conn)?;
                    crate::db_migrate::verify_v75_schema(&conn)?;
                    crate::db_migrate::verify_v76_schema(&conn)?;
                    crate::db_migrate::verify_v77_schema(&conn)?;
                    crate::db_migrate::verify_v78_schema(&conn)?;
                    crate::db_migrate::verify_v79_schema(&conn)?;
                    crate::db_migrate::verify_v80_schema(&conn)?;
                    crate::db_migrate::verify_v81_schema(&conn)?;
                    crate::db_migrate::verify_v82_schema(&conn)?;
                    crate::db_migrate::verify_v83_schema(&conn)?;
                    crate::db_migrate::verify_v84_schema(&conn)?;
                    crate::db_migrate::verify_v85_schema(&conn)?;
                    crate::db_migrate::verify_v86_schema(&conn)?;
                    crate::db_migrate::verify_v87_schema(&conn)?;
                    crate::db_migrate::verify_v88_schema(&conn)?;
                    crate::db_migrate::verify_v89_schema(&conn)?;
                    crate::db_migrate::verify_v90_schema(&conn)?;
                    crate::db_migrate::verify_v91_schema(&conn)?;
                    crate::db_migrate::verify_v92_schema(&conn)?;
                    crate::db_migrate::verify_v93_schema(&conn)?;
                    crate::db_migrate::verify_v94_schema(&conn)?;
                    crate::db_migrate::verify_v95_schema(&conn)?;
                    crate::db_migrate::verify_v96_schema(&conn)?;
                    crate::db_migrate::verify_v97_schema(&conn)?;
                    crate::db_migrate::verify_v98_schema(&conn)?;
                    crate::db_migrate::verify_v99_schema(&conn)?;
                    crate::db_migrate::verify_v100_schema(&conn)?;
                    crate::db_migrate::verify_v101_schema(&conn)?;
                    crate::db_migrate::verify_v102_schema(&conn)?;
                    crate::db_migrate::verify_v103_schema(&conn)?;
                    crate::db_migrate::verify_v104_schema(&conn)?;
                    crate::db_migrate::verify_v105_schema(&conn)?;
                    crate::db_migrate::verify_v106_schema(&conn)?;
                    crate::db_migrate::verify_v107_schema(&conn)?;
                    crate::db_migrate::verify_v108_schema(&conn)?;
                    crate::db_migrate::verify_v109_schema(&conn)?;
                    crate::db_migrate::verify_v110_schema(&conn)?;
                    crate::db_migrate::verify_v111_schema(&conn)?;
                    crate::db_migrate::verify_v112_schema(&conn)?;
                    crate::db_migrate::verify_v113_schema(&conn)?;
                    crate::db_migrate::verify_v114_schema(&conn)?;
                    // Read-only: a plain open takes no write lock. The
                    // insert probe runs on the migration path below.
                    crate::db_migrate::verify_v116_shape(&conn)?;
                    crate::db_migrate::verify_v117_schema(&conn)?;
                    crate::db_migrate::verify_v118_schema(&conn)?;
                    crate::db_migrate::verify_v124_schema(&conn)?;
                    crate::db_migrate::verify_v125_schema(&conn)?;
                    crate::db_migrate::verify_v126_schema(&conn)?;
                    crate::db_migrate::verify_v127_schema(&conn)?;
                    crate::db_migrate::verify_v128_schema(&conn)?;
                    crate::db_migrate::verify_v129_schema(&conn)?;
                    crate::db_migrate::verify_v130_schema(&conn)?;
                    crate::db_migrate::verify_v132_schema(&conn)?;
                    crate::db_control::verify_v133_schema(&conn)?;
                    crate::db_migrate::verify_v134_schema(&conn)?;
                    crate::db_migrate::verify_v135_schema(&conn)?;
                    crate::db_control::verify_v136_schema(&conn)?;
                    crate::db_migrate::verify_v137_schema(&conn)?;
                    crate::db_migrate::verify_v138_schema(&conn)?;
                    crate::db_migrate::verify_hibernations_v139_schema(&conn)?;
                    crate::db_migrate::verify_v140_schema(&conn)?;
                    crate::db_migrate::verify_v141_schema(&conn)?;
                    crate::db_model_proxy::verify_v142_schema(&conn)?;
                    crate::db_model_proxy::verify_v143_schema(&conn)?;
                    crate::db_migrate::verify_v144_schema(&conn)?;
                    crate::db_control::verify_pairing_allow_topics_schema(&conn)?;
                    crate::db_control::verify_control_idempotency_schema(&conn)?;
                    crate::db_migrate::verify_v147_schema(&conn)?;
                    crate::db_migrate::verify_v148_schema(&conn)?;
                    crate::db_migrate::verify_v149_schema(&conn)?;
                    crate::db_lead_events::verify_v149_schema(&conn)?;
                    crate::db_migrate::verify_v151_schema(&conn)?;
                    Ok(())
                };
                if let Some(key) = verification_key {
                    db_open_memo::verify_once(key, verify_schema)?;
                } else {
                    verify_schema()?;
                }
            }
            return Ok(Db {
                conn,
                schema_mismatch: None,
                startup_pruned_notifications: 0,
                _live: LiveHandle::new(),
                _slot: None,
                memory_uri: None,
                immutable_read_only: false,
            });
        }
        // Forward migration of an existing database: keep a verified, rotated copy
        // next to it first (the schema is forward-only). A failed backup warns but
        // never blocks startup.
        if ver > 0
            && let Some(file) = filesystem_path.filter(|path| !path.as_os_str().is_empty())
        {
            match crate::db_backup::backup_before_migration(&conn, file, ver, chrono::Utc::now()) {
                Ok(backup) => tracing::info!(
                    target: "thegn::db",
                    from = ver,
                    to = SCHEMA_VERSION,
                    backup = %backup.display(),
                    "backed up the state database before migrating"
                ),
                Err(error) => tracing::warn!(
                    target: "thegn::db",
                    %error,
                    "could not back up the state database before migrating; continuing"
                ),
            }
        }
        // The v2→v3 remap has no faithful transform — drop & recreate. Guard it
        // to `ver < 3` so later, purely-additive bumps (v3→v4: new `tab_layout`
        // /`session_state` tables, created below) don't wipe a v3 user's data.
        if ver < 3 {
            conn.execute_batch(
                "DROP TABLE IF EXISTS tabs;
                 DROP TABLE IF EXISTS worktrees;
                 DROP TABLE IF EXISTS workspaces;",
            )?;
            // Add the session_name column to a pre-existing repos table (no-op /
            // ignored error on a fresh DB, where the CREATE below adds it).
            let _ = conn.execute("ALTER TABLE repos ADD COLUMN session_name TEXT", []); // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        }
        // v28: `my_work_cache` re-keyed from a single `id=0` row to per-`scope`
        // rows. It's a pure cache (rebuilt by the background worker), so drop the
        // old-shape table here; the CREATE below recreates it with the new shape
        // and the next refresh repopulates it.
        if ver < 28 {
            let _ = conn.execute("DROP TABLE IF EXISTS my_work_cache", []); // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        }
        // v45: `issue_cache`/`issue_projects` gain an `account` PK column so
        // multiple accounts per provider don't clobber each other. Pure caches
        // (rebuilt by the background refresh), so drop the old-shape tables here;
        // the CREATE below recreates them with the new PK and the next refresh
        // repopulates. `account=''` is the legacy/synthesized-account sentinel.
        if ver < 45 {
            // best-effort: idempotent additive migration: the ignore is the already-applied no-op
            let _ = conn.execute_batch(
                "DROP TABLE IF EXISTS issue_cache;
                 DROP TABLE IF EXISTS issue_projects;",
            );
        }
        // NB: user_version is stamped at the END of init (not here), AFTER the
        // schema batch + every `ver`-gated post-batch cleanup, so a crash mid-init
        // leaves the OLD version on disk and the next open re-runs the (idempotent)
        // gated steps rather than skipping a migration that never actually ran.
        // A newer-schema DB (different branch sharing this file): warn + tolerate.
        let schema_mismatch = crate::db_migrate::detect_newer_schema(ver, SCHEMA_VERSION);

        let _ = conn.execute("ALTER TABLE worktrees ADD COLUMN sandbox_backend TEXT", []); // best-effort: idempotent additive migration: the ignore is the already-applied no-op
        // v31: per-language LOC report JSON alongside the total (idempotent).
        let _ = conn.execute("ALTER TABLE loc_cache ADD COLUMN report_json TEXT", []); // best-effort: idempotent additive migration: the ignore is the already-applied no-op

        // One transaction for the whole schema: execute_batch otherwise
        // autocommits per statement — a dozen WAL commits where one will do.
        conn.execute_batch(
            r#"
            BEGIN;
            CREATE TABLE IF NOT EXISTS repos (
              path         TEXT PRIMARY KEY,
              name         TEXT,
              first_seen   INTEGER,
              last_opened  INTEGER,
              open_count   INTEGER DEFAULT 0,
              seq          INTEGER DEFAULT 0,
              session_name TEXT
            );
            CREATE TABLE IF NOT EXISTS workspaces (
              repo_path    TEXT PRIMARY KEY,
              name         TEXT,
              created_at   INTEGER,
              last_active  INTEGER,
              env_name     TEXT
            );
            CREATE TABLE IF NOT EXISTS worktrees (
              worktree     TEXT PRIMARY KEY,
              session_name TEXT,
              tab_name     TEXT,
              repo_path    TEXT,
              branch       TEXT,
              agent        TEXT,
              created_at   INTEGER,
              location     TEXT,
              sandbox_backend TEXT,
              env_name     TEXT
            );
            CREATE TABLE IF NOT EXISTS pr_cache (
              worktree   TEXT PRIMARY KEY,
              branch     TEXT,
              json       TEXT,
              fetched_at INTEGER
            );
            -- v63: complete PR review conversation + PR-head diff snapshot.
            -- Identity columns make stale cache validation possible without
            -- parsing the payload and the JSON is replaced atomically.
            CREATE TABLE IF NOT EXISTS pr_review_cache (
              worktree   TEXT PRIMARY KEY,
              branch     TEXT NOT NULL,
              pr_number  INTEGER NOT NULL,
              head_oid   TEXT NOT NULL,
              json       TEXT NOT NULL,
              fetched_at INTEGER NOT NULL
            );
            -- CI run-history cache per worktree (TTL'd JSON `Vec<ci::CiRun>`),
            -- so the CI panel/view paint instantly from cache then hydrate live
            -- off the loop — exactly like `pr_cache` (AV group).
            CREATE TABLE IF NOT EXISTS ci_runs_cache (
              worktree   TEXT PRIMARY KEY,
              branch     TEXT,
              json       TEXT,
              fetched_at INTEGER
            );
            -- v62: bounded, redacted per-job CI log tails. The provider is
            -- authoritative; this table only makes read paths instant and
            -- resilient to a transient provider failure.
            CREATE TABLE IF NOT EXISTS ci_log_cache (
              worktree   TEXT NOT NULL,
              run_id     TEXT NOT NULL,
              job_id     TEXT NOT NULL,
              job_name   TEXT NOT NULL,
              head_sha   TEXT NOT NULL DEFAULT '',
              text       TEXT NOT NULL,
              truncated  INTEGER NOT NULL DEFAULT 0,
              redacted   INTEGER NOT NULL DEFAULT 1,
              fetched_at INTEGER NOT NULL,
              PRIMARY KEY (worktree, run_id, job_id)
            );
            CREATE INDEX IF NOT EXISTS idx_ci_log_cache_worktree
              ON ci_log_cache(worktree, fetched_at);
            -- Verified failed-job identities outlive the bounded CI log cache.
            CREATE TABLE IF NOT EXISTS ci_run_failed_jobs (
              worktree TEXT NOT NULL,
              run_id   TEXT NOT NULL,
              job_id   TEXT NOT NULL,
              job_name TEXT NOT NULL,
              PRIMARY KEY (worktree, run_id, job_id)
            );
            -- v62: intent marker for a single `(worktree, run, job, head)`
            -- autofix spend. It is cache-side state, never provider truth.
            CREATE TABLE IF NOT EXISTS ci_autofix_dedupe (
              worktree   TEXT NOT NULL,
              run_id     TEXT NOT NULL,
              job_id     TEXT NOT NULL,
              head_sha   TEXT NOT NULL,
              claimed_at INTEGER NOT NULL,
              PRIMARY KEY (worktree, run_id, job_id, head_sha)
            );
            -- Last computed `diff --files` TSV per worktree, so the panel can
            -- paint instantly from cache (via `panel-snapshot`) and hydrate live.
            CREATE TABLE IF NOT EXISTS diff_cache (
              worktree   TEXT PRIMARY KEY,
              files      TEXT,
              fetched_at INTEGER
            );
            -- Latest structured commit feed per worktree. The host paints the
            -- commits panel from this cache immediately, then refreshes it on a
            -- background worker so `git log` never gates opening the sidebar.
            CREATE TABLE IF NOT EXISTS commit_cache (
              worktree   TEXT PRIMARY KEY,
              json       TEXT,
              fetched_at INTEGER
            );
            -- Per-worktree tokei report, written by the off-loop LOC scan and
            -- painted from here (see `measure::loc`). `loc` is the pre-v31 total
            -- and is now WRITE-ONLY: every reader goes through `report_json`,
            -- which carries the total alongside the per-language rows. Kept
            -- deliberately rather than migrated away — dropping a column costs a
            -- schema bump for no user-visible gain, and the plain integer keeps
            -- the table legible to `sqlite3` and to any pre-v31 reader.
            CREATE TABLE IF NOT EXISTS loc_cache (
              worktree    TEXT PRIMARY KEY,
              loc         INTEGER,
              report_json TEXT,
              fetched_at  INTEGER
            );
            -- v20: per-worktree disk usage (bytes). `size_bytes` is the whole
            -- checkout, `target_bytes` the `target/` subtree. Populated by an
            -- off-loop background scan; the UI paints sizes from this cache so
            -- the (seconds-long) `du` never touches the event/hydration loop.
            CREATE TABLE IF NOT EXISTS worktree_disk (
              worktree     TEXT PRIMARY KEY,
              size_bytes   INTEGER,
              target_bytes INTEGER,
              fetched_at   INTEGER
            );
            -- v48: last OSC window title per worktree. The sidebar renders each
            -- worktree's dynamic (process-set) title; it lives only in the live
            -- pane emulator, so without this it vanished when the worktree's
            -- workspace was parked / cold-resurrected / on restart. Seeded into
            -- the sidebar map at startup and refreshed on change.
            CREATE TABLE IF NOT EXISTS worktree_titles (
              worktree   TEXT PRIMARY KEY,
              last_title TEXT,
              updated_at INTEGER
            );
            -- Latest test-explorer state per worktree. This is a cache, not a
            -- history log: full timelines live in the later activity/audit layer.
            CREATE TABLE IF NOT EXISTS test_cache (
              worktree   TEXT PRIMARY KEY,
              json       TEXT,
              fetched_at INTEGER
            );
            -- A stable, globally-unique slug per repo: the prefix of every tab
            -- that repo owns (`{slug}/…`). Assigned once with collision suffixing
            -- so two repos with the same basename get distinct tabs.
            CREATE TABLE IF NOT EXISTS repo_slugs (
              repo_path TEXT PRIMARY KEY,
              slug      TEXT NOT NULL
            );
            -- Command-palette frecency: how often / how recently each action or
            -- nav target was chosen, so the palette floats them up on an empty
            -- query. `key` is the row's stable frecency key (e.g. "new-worktree",
            -- "wt:/path", "repo:/path").
            CREATE TABLE IF NOT EXISTS palette_usage (
              key        TEXT PRIMARY KEY,
              count      INTEGER DEFAULT 0,
              last_used  INTEGER
            );
            -- v6: the native host owns the layout. A worktree group is one
            -- sidebar worktree owning an ordered set of tabs; each tab carries
            -- its serialized pane tree (CenterTree JSON) and focused leaf —
            -- enough to rebuild every worktree and tab on resurrect.
            CREATE TABLE IF NOT EXISTS tab_groups (
              session_name TEXT NOT NULL,
              name         TEXT NOT NULL,
              kind         TEXT NOT NULL,
              worktree     TEXT NOT NULL,
              ordinal      INTEGER NOT NULL,
              active_tab   INTEGER NOT NULL DEFAULT 0,
              PRIMARY KEY (session_name, name)
            );
            CREATE TABLE IF NOT EXISTS group_tabs (
              session_name TEXT NOT NULL,
              group_name   TEXT NOT NULL,
              ordinal      INTEGER NOT NULL,
              title        TEXT NOT NULL,
              pane_tree    TEXT NOT NULL,
              focused_pane INTEGER NOT NULL DEFAULT 0,
              pane_cwds    TEXT,
              pane_cmds    TEXT,
              pane_sessions TEXT,
              scrollback_snapshot TEXT,
              PRIMARY KEY (session_name, group_name, ordinal)
            );
            -- v4: which tab (v6: which worktree group) was active at exit.
            CREATE TABLE IF NOT EXISTS session_state (
              session_name TEXT PRIMARY KEY,
              active_tab   TEXT,
              updated_at   INTEGER
            );
            -- v5: a small key-value store for the sidebar's persisted view
            -- state. `scope` namespaces a key (session_name, a workspace slug,
            -- or "" for global); `key` is e.g. "collapse:<slug>", "sort_mode",
            -- "sidebar_cols", "pin:<slug>", "pin_ordinal:<slug>". Survives
            -- session resurrection alongside the rest of the layout.
            CREATE TABLE IF NOT EXISTS ui_state (
              scope TEXT NOT NULL,
              key   TEXT NOT NULL,
              value TEXT,
              PRIMARY KEY (scope, key)
            );
            CREATE INDEX IF NOT EXISTS idx_worktrees_session_tab
              ON worktrees (session_name, tab_name);
            -- v7: reflog undo bookkeeping — the reset targets WE wrote, so the
            -- undo planner can tell its own resets from user actions (capped
            -- per worktree on insert).
            CREATE TABLE IF NOT EXISTS undo_marks (
              worktree TEXT NOT NULL,
              sha      TEXT NOT NULL,
              ts       INTEGER NOT NULL,
              PRIMARY KEY (worktree, sha)
            );
            -- v7: open-PRs-by-branch cache per repo (JSON array), so branch
            -- rows can render PR badges without a network call.
            CREATE TABLE IF NOT EXISTS pr_branch_cache (
              repo_root  TEXT PRIMARY KEY,
              json       TEXT,
              fetched_at INTEGER
            );
            -- v9: cached issue list per (repo, provider). The JSON column holds
            -- a `Vec<Issue>` array; the host panel reads from this cache
            -- immediately on open (zero network latency) and a background worker
            -- refreshes it on a 60s interval.
            -- v45: `account` (the `[[issue_accounts]]` name, `''` for the
            -- legacy single-account path) joins the PK so multiple accounts of
            -- one provider cache independently.
            CREATE TABLE IF NOT EXISTS issue_cache (
              repo_root  TEXT    NOT NULL,
              provider   TEXT    NOT NULL,
              account    TEXT    NOT NULL DEFAULT '',
              json       TEXT    NOT NULL,
              fetched_at INTEGER NOT NULL,
              PRIMARY KEY (repo_root, provider, account)
            );
            -- v9: which issues the user has explicitly linked to a worktree,
            -- surfaced as tabbar badges and palette quick-links.
            CREATE TABLE IF NOT EXISTS issue_links (
              worktree_path TEXT    NOT NULL,
              issue_id      TEXT    NOT NULL,
              linked_at     INTEGER NOT NULL,
              PRIMARY KEY (worktree_path, issue_id)
            );
            -- v10: directional blocking relationships between issues.
            CREATE TABLE IF NOT EXISTS issue_relations (
              issue_id   TEXT    NOT NULL,
              related_id TEXT    NOT NULL,
              kind       TEXT    NOT NULL,
              provider   TEXT    NOT NULL,
              fetched_at INTEGER NOT NULL,
              PRIMARY KEY (issue_id, related_id, kind)
            );
            -- v10: project/sprint/milestone cache per repo+provider.
            -- v45: `account` joins the PK (see `issue_cache`).
            CREATE TABLE IF NOT EXISTS issue_projects (
              repo_root  TEXT    NOT NULL,
              provider   TEXT    NOT NULL,
              account    TEXT    NOT NULL DEFAULT '',
              json       TEXT    NOT NULL,
              fetched_at INTEGER NOT NULL,
              PRIMARY KEY (repo_root, provider, account)
            );
            -- v18 / v28: the unified "My Work" feed of `Vec<WorkRow>` JSON —
            -- assigned issues (all providers), review-requested / authored PRs,
            -- and high-priority notifications. v28 re-keys it by `scope`: the
            -- active repo's root path for the default (repo-scoped) feed, or `"*"`
            -- for the cross-repo "all" toggle. Refreshed on a background worker.
            CREATE TABLE IF NOT EXISTS my_work_cache (
              scope      TEXT    PRIMARY KEY,
              json       TEXT    NOT NULL,
              fetched_at INTEGER NOT NULL
            );
            -- v11: notification inbox. Rows accumulate from the diff engine;
            -- the panel inbox marks them read.
            CREATE TABLE IF NOT EXISTS notifications (
              id             INTEGER PRIMARY KEY AUTOINCREMENT,
              kind           TEXT    NOT NULL,
              issue_id       TEXT    NOT NULL,
              message        TEXT    NOT NULL,
              created_at_ms  INTEGER NOT NULL,
              read           INTEGER NOT NULL DEFAULT 0,
              worktree_path  TEXT    NOT NULL DEFAULT ''
            );
            -- Supporting index for the two hot inbox queries: the per-hydration
            -- unread-badge count (`WHERE read=0 AND kind IN(…) GROUP BY
            -- worktree_path`, run twice per hydration) and the newest-first
            -- inbox list. Without it every count/list is a full table scan +
            -- sort, and the table grows monotonically (read rows are marked, not
            -- deleted, and only pruned by `prune_notifications`).
            CREATE INDEX IF NOT EXISTS idx_notifications_unread
              ON notifications (read, kind, worktree_path);
            CREATE INDEX IF NOT EXISTS idx_notifications_created
              ON notifications (created_at_ms DESC);
            -- v41 (re-keyed in v50): acknowledgement of a "Needs you" attention
            -- signal. Stores the exact (reason, since, episode) that was showing
            -- when the user quieted it, so the nag stays silenced for *that
            -- episode* only (a changed reason, advanced `since`, or a new
            -- `episode` re-fires — see `attention::AttentionScore::is_acked_by`).
            --
            -- v50 keys on (worktree_path, reason), not worktree_path alone: a
            -- worktree can carry several needs-you signals at once and `score`
            -- only ever reports the most urgent, so a single-row-per-worktree key
            -- meant acking the winner destroyed the ack for the one it outranked.
            -- `episode` gives cache-derived signals (CI runs, PR checks) an
            -- identity of their own; without it they had only a null `since` and
            -- could not be told apart episode-to-episode.
            --
            -- Purely additive cache; git / live state is truth, so a stale row
            -- just re-nags harmlessly.
            CREATE TABLE IF NOT EXISTS attention_acks (
              worktree_path TEXT    NOT NULL,
              reason        TEXT    NOT NULL,
              since         INTEGER,
              episode       INTEGER NOT NULL DEFAULT 0,
              acked_at      INTEGER NOT NULL DEFAULT 0,
              PRIMARY KEY (worktree_path, reason)
            );
            -- v12: agent dispatch registry.  Each row tracks one AI coding
            -- agent assigned to work on one issue in a dedicated worktree.
            CREATE TABLE IF NOT EXISTS agent_dispatches (
              id               INTEGER PRIMARY KEY AUTOINCREMENT,
              issue_id         TEXT    NOT NULL,
              worktree_path    TEXT    NOT NULL,
              agent_name       TEXT    NOT NULL,
              dispatched_at_ms INTEGER NOT NULL,
              status           TEXT    NOT NULL DEFAULT 'queued',
              report           TEXT,
              task_kind        TEXT,
              source_key       TEXT,
              source_revision  TEXT,
              content_revision TEXT,
              prompt           TEXT,
              expected_head_oid TEXT,
              pending_source_revision TEXT,
              pending_content_revision TEXT,
              pending_prompt TEXT,
              pending_expected_head_oid TEXT,
              pending_role TEXT,
              pending_worktree_path TEXT,
              forge_action_attempts INTEGER NOT NULL DEFAULT 0,
              next_forge_action_at_ms INTEGER
            );
            -- v61: per-row progress queue — a worker or monitor appends short
            -- notes (≤4 KiB), read newest-last by dispatch status.
            -- Kept separate from `agent_dispatches.note` (the daemon's
            -- transport-retry observer ledger): conflating them would make
            -- every progress read re-parse for transport artifacts.
            CREATE TABLE IF NOT EXISTS agent_dispatch_notes (
              id             INTEGER PRIMARY KEY AUTOINCREMENT,
              dispatch_id    INTEGER NOT NULL,
              created_at_ms  INTEGER NOT NULL,
              text           TEXT    NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_dispatch_notes_dispatch
              ON agent_dispatch_notes (dispatch_id, created_at_ms);
            -- v13: sandbox audit trail.  Exec events (commands run inside
            -- containers), network events (outbound connections), and GC events
            -- (orphan teardown) from the sandbox subsystem.
            CREATE TABLE IF NOT EXISTS container_events (
              id        INTEGER PRIMARY KEY AUTOINCREMENT,
              worktree  TEXT    NOT NULL,
              ts        INTEGER NOT NULL,
              kind      TEXT    NOT NULL,
              detail    TEXT,
              exit_code INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_container_events_wt
              ON container_events (worktree, ts DESC);
            -- Named, reusable pane-layout snapshots (items 99/115): an abstract
            -- LayoutSpec (splits + per-leaf programs) serialized to JSON, recalled
            -- by name from the palette or applied as a worktree-template layout.
            CREATE TABLE IF NOT EXISTS layouts (
              name       TEXT PRIMARY KEY,
              spec       TEXT NOT NULL,
              created_at INTEGER NOT NULL
            );
            -- accounts: thegn-managed coding-agent credential homes for
            -- client-side account switching (item 656). Config `[[accounts]]`
            -- entries are merged in read-only at the call site; this table holds
            -- accounts created by the in-app "Add account" login flow. `dir` is
            -- the credential home (CODEX_HOME / CLAUDE_CONFIG_DIR); `managed` is 1
            -- when thegn owns the dir. Active-account pointers live in ui_state
            -- under scope `account:<provider>[:ws:<slug>|:wt:<path>]`.
            CREATE TABLE IF NOT EXISTS accounts (
              provider   TEXT    NOT NULL,
              name       TEXT    NOT NULL,
              dir        TEXT    NOT NULL,
              managed    INTEGER NOT NULL DEFAULT 1,
              created_at INTEGER NOT NULL,
              last_used  INTEGER,
              PRIMARY KEY (provider, name)
            );
            -- merge_queue (v22): the local fold-actor's queue + result cache,
            -- keyed by worktree. Git stays the source of truth; this is the UI
            -- feed and the durable record of what landed / what was deferred.
            -- status (the full vocabulary; MqStatus::parse is the one decoder):
            --   queued | folding | verifying | agent_running
            --   landed | ready
            --   deferred | gate_failed | gate_error | agent_blocked | needs_human
            -- gate_failed = the gate RAN and went red (a verdict about the code);
            -- gate_error  = the gate could not RUN (an environment fact). They are
            --               separate because only the former may wake the fixing agent.
            -- agent_blocked = agent isolation/environment policy prevented dispatch;
            --                 this is not a code verdict and consumes no attempt.
            CREATE TABLE IF NOT EXISTS merge_queue (
              worktree       TEXT PRIMARY KEY,
              branch         TEXT NOT NULL,
              target_branch  TEXT NOT NULL,
              status         TEXT NOT NULL DEFAULT 'queued',
              queued_at      INTEGER NOT NULL,
              updated_at     INTEGER NOT NULL,
              result_oid     TEXT,
              conflict_paths TEXT,
              error_detail   TEXT,
              -- v44: the worktree's location (mirrored from worktrees.location at
              -- enqueue) so a cross-host drain can attribute a row to a host and
              -- decide whether to fetch its tip into the target store.
              location       TEXT,
              -- v49: agent-dispatch attempts spent on this row, so the budget
              -- survives the drain that spent it. It used to be a per-call local,
              -- so a `needs_human` row that had already exhausted
              -- `agent_max_attempts` got the full budget again on every drain.
              agent_attempts INTEGER NOT NULL DEFAULT 0,
              isolated       INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_merge_queue_status
              ON merge_queue (status, queued_at);
            -- pr_queue (v50): the PR queue — pull requests being shepherded on a
            -- forge. Keyed by `<repo_root>#<number>`, NOT by worktree, because a
            -- queued PR need not have a local checkout (`worktree` is nullable).
            -- status (PrqStatus::parse is the one decoder):
            --   watching | blocked_ci | blocked_conflict | blocked_review
            --   agent_running | ready | merging | merged | needs_human | closed
            -- `last_head_oid` is what makes the team-safety rules work: a head
            -- thegn did not produce means someone else pushed, which both refills
            -- the agent budget and (under pause_on_foreign_push) stops the agent
            -- rather than racing a teammate.
            CREATE TABLE IF NOT EXISTS pr_queue (
              key            TEXT PRIMARY KEY,
              repo_root      TEXT NOT NULL,
              number         INTEGER NOT NULL,
              worktree       TEXT,
              branch         TEXT NOT NULL,
              base_branch    TEXT NOT NULL DEFAULT '',
              forge          TEXT NOT NULL DEFAULT 'github',
              status         TEXT NOT NULL DEFAULT 'watching',
              blocker        TEXT,
              detail         TEXT,
              agent_attempts INTEGER NOT NULL DEFAULT 0,
              last_head_oid  TEXT,
              queued_at      INTEGER NOT NULL,
              updated_at     INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_pr_queue_repo
              ON pr_queue (repo_root, status, queued_at);
            -- usage_samples (v53): AI-account rate-limit history, one row per
            -- (account, window) per poll. Feeds the usage section's trend
            -- sparkline and the "you'll hit the cap at …" forecast. `account_key`
            -- is the account's stable identity (see `usage::AccountUsage::key`),
            -- NOT a credential path, so history survives a home being moved or
            -- re-adopted. A pure cache; safe to drop at any time.
            CREATE TABLE IF NOT EXISTS usage_samples (
              account_key  TEXT NOT NULL,
              window       TEXT NOT NULL,
              used_percent REAL NOT NULL,
              resets_at    INTEGER,
              sampled_at   INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_usage_samples
              ON usage_samples (account_key, window, sampled_at);
            -- The read index above is leading-column-keyed, so the retention
            -- DELETE (which knows only a time) would scan the table without
            -- this one.
            CREATE INDEX IF NOT EXISTS idx_usage_samples_time
              ON usage_samples (sampled_at);
            -- env_base_snapshots (v25): a per-(repo, env) provider snapshot that
            -- already has the repo's nix devShell built, so a NEW worktree-sprite is
            -- created FROM it (instant) instead of rebuilding the toolchain. Keyed
            -- with the flake.lock hash so a lockfile change invalidates the base.
            CREATE TABLE IF NOT EXISTS env_base_snapshots (
              repo_path    TEXT NOT NULL,
              env_name     TEXT NOT NULL,
              snapshot_id  TEXT NOT NULL,
              lock_hash    TEXT NOT NULL,
              updated_at   INTEGER NOT NULL,
              PRIMARY KEY (repo_path, env_name)
            );
            -- intents (v37): the CLI→compositor mailbox (`thegn open`).
            -- Same pattern as notifications: a CLI process writes a row, the
            -- live compositor's model refresh claims-and-deletes it (~1s).
            -- No IPC by design.
            CREATE TABLE IF NOT EXISTS intents (
              id         INTEGER PRIMARY KEY AUTOINCREMENT,
              kind       TEXT    NOT NULL,
              payload    TEXT    NOT NULL,
              created_at INTEGER NOT NULL
            );
            -- semantic blast-radius graph (v42, items 313/316): the inter-entity
            -- impact graph, sourced from LSP `references` off the event loop.
            -- Pure derived state — a fresh DB rebuilds it from the fs-watcher, so
            -- no backfill on upgrade. `file` is the absolute worktree path;
            -- `id` = hash(repo, file, name, kind); `span` is "start-end" (1-based
            -- inclusive lines); `source_hash` is the file source at parse time.
            CREATE TABLE IF NOT EXISTS sem_entity (
              id          TEXT PRIMARY KEY,
              file        TEXT NOT NULL,
              name        TEXT NOT NULL,
              kind        TEXT NOT NULL,
              span        TEXT NOT NULL,
              source_hash TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sem_entity_file ON sem_entity (file);
            -- sem_edge: caller (src) → callee (dst). kind: 'ref' | 'call' | 'test'.
            CREATE TABLE IF NOT EXISTS sem_edge (
              src_id TEXT NOT NULL,
              dst_id TEXT NOT NULL,
              kind   TEXT NOT NULL,
              PRIMARY KEY (src_id, dst_id, kind)
            );
            CREATE INDEX IF NOT EXISTS idx_sem_edge_dst ON sem_edge (dst_id);
            -- v47: device-flow access token per Kaneo instance (`base_url`).
            -- Written by `thegn kaneo login`; the Kaneo issue backend falls back
            -- to it when no `api_key` is configured. A cache/credential store,
            -- not a source of truth — safe to drop (re-login re-populates).
            CREATE TABLE IF NOT EXISTS kaneo_auth (
              base_url   TEXT PRIMARY KEY,
              token      TEXT NOT NULL,
              fetched_at INTEGER NOT NULL
            );
            -- v57: live "raised hand" state, one row per daemon session. An OSC 9 /
            -- OSC 777;notify signal is LIVE STATE — deleted the moment the user answers —
            -- not an inbox event, so it no longer appends one `agent_attention`
            -- notification per agent turn (THE-68). This row is the cross-process channel
            -- from the session actor to the compositor's attention scorer. Pure cache:
            -- reaped on answer, on session end, on daemon boot, on `del_worktree`, and by
            -- the startup age sweep.
            CREATE TABLE IF NOT EXISTS session_attention (
              session       TEXT PRIMARY KEY,
              worktree_path TEXT NOT NULL,
              title         TEXT NOT NULL,
              body          TEXT NOT NULL,
              since         INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_session_attention_wt
              ON session_attention (worktree_path);
            -- v64: trusted automation throttle/override state. JSON columns
            -- hold bounded pure-engine ledgers; losing them only resets
            -- throttles and never disables configured rules.
            CREATE TABLE IF NOT EXISTS automation_state (
              rule_id           TEXT PRIMARY KEY,
              enabled_override  INTEGER,
              last_fired_at     INTEGER,
              recent_fires_json TEXT NOT NULL DEFAULT '[]',
              action_fires_json TEXT NOT NULL DEFAULT '{}',
              once_keys_json    TEXT NOT NULL DEFAULT '[]',
              updated_at        INTEGER NOT NULL
            );
            -- v64: metadata-only action audit. Summaries are bounded by the
            -- runtime; full prompts, event bodies, and secrets never land here.
            CREATE TABLE IF NOT EXISTS automation_runs (
              id             INTEGER PRIMARY KEY AUTOINCREMENT,
              rule_id        TEXT NOT NULL,
              event_id       TEXT NOT NULL,
              event_key      TEXT NOT NULL,
              trigger_kind   TEXT NOT NULL,
              event_summary  TEXT NOT NULL DEFAULT '',
              action_cap     TEXT NOT NULL,
              action_summary TEXT NOT NULL DEFAULT '',
              outcome        TEXT NOT NULL,
              skip_reason    TEXT,
              error          TEXT,
              started_at     INTEGER NOT NULL,
              finished_at    INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_automation_runs_rule_time
              ON automation_runs (rule_id, started_at DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_automation_runs_outcome_time
              ON automation_runs (outcome, started_at DESC);
            COMMIT;
            "#,
        )?;
        crate::db_migrate::additive_schema(&conn)?;
        // v6: flat v4/v5 `tab_layout` → worktree groups (idempotent).
        migrate_tab_layout_v6(&conn);
        crate::host_db::migrate_v30(&conn)?;
        crate::db_placement::migrate_v34(&conn)?;
        crate::host_db::migrate_v35(&conn);
        crate::db_compute::migrate_v36(&conn)?;
        crate::db_iroh::migrate_v38(&conn)?;
        crate::db_control::migrate_v40(&conn)?;
        crate::db_calendar::migrate_v52(&conn)?;
        crate::db_model_proxy::migrate_v54(&conn)?;
        crate::db_migrate::migrate_v62(&conn)?;
        crate::db_migrate::migrate_v63_leases(&conn)?;
        crate::db_migrate::migrate_v64(&conn)?;
        crate::db_migrate::migrate_v66(&conn)?;
        crate::db_migrate::migrate_v67(&conn)?;
        crate::db_control::migrate_v68(&conn)?;
        crate::db_migrate::migrate_v69(&conn)?;
        crate::db_migrate::migrate_v70(&conn)?;
        crate::db_migrate::migrate_v71(&conn)?;
        crate::db_migrate::migrate_v72(&conn)?;
        crate::db_migrate::migrate_v73(&conn)?;
        crate::db_migrate::migrate_v74(&conn)?;
        crate::db_migrate::migrate_v75(&conn)?;
        crate::db_migrate::migrate_v76(&conn)?;
        crate::db_migrate::migrate_v77(&conn)?;
        crate::db_migrate::migrate_v78(&conn)?;
        crate::db_migrate::migrate_v79(&conn)?;
        crate::db_migrate::migrate_v80(&conn)?;
        crate::db_migrate::migrate_v81(&conn)?;
        crate::db_migrate::migrate_v82(&conn)?;
        crate::db_migrate::migrate_v83(&conn)?;
        crate::db_migrate::migrate_v84(&conn)?;
        crate::db_migrate::migrate_v85(&conn)?;
        crate::db_migrate::migrate_v86(&conn)?;
        crate::db_migrate::migrate_v87(&conn)?;
        crate::db_migrate::migrate_v88(&conn)?;
        crate::db_migrate::migrate_v89(&conn)?;
        crate::db_migrate::migrate_v90(&conn)?;
        crate::db_migrate::migrate_v91(&conn)?;
        crate::db_migrate::migrate_v92(&conn)?;
        crate::db_migrate::migrate_v93(&conn)?;
        crate::db_migrate::migrate_v94(&conn)?;
        crate::db_migrate::migrate_v95(&conn, ver < 95)?;
        crate::db_migrate::migrate_v96(&conn)?;
        crate::db_migrate::migrate_v97(&conn)?;
        crate::db_migrate::migrate_v98(&conn)?;
        crate::db_migrate::migrate_v99(&conn)?;
        crate::db_migrate::migrate_v100(&conn)?;
        crate::db_migrate::migrate_v101(&conn)?;
        crate::db_migrate::migrate_v102(&conn)?;
        crate::db_migrate::migrate_v103(&conn)?;
        crate::db_migrate::migrate_v104(&conn)?;
        crate::db_migrate::migrate_v105(&conn)?;
        crate::db_migrate::migrate_v106(&conn)?;
        crate::db_migrate::migrate_v107(&conn)?;
        crate::db_migrate::migrate_v108(&conn)?;
        crate::db_migrate::migrate_v109(&conn)?;
        crate::db_migrate::migrate_v110(&conn)?;
        crate::db_migrate::migrate_v111(&conn)?;
        crate::db_migrate::migrate_v112(&conn)?;
        crate::db_migrate::migrate_v113(&conn)?;
        crate::db_migrate::migrate_v114(&conn)?;
        crate::db_migrate::migrate_v116(&conn)?;
        crate::db_migrate::migrate_v117(&conn)?;
        crate::db_migrate::migrate_v118(&conn)?;
        if ver < 119 {
            for collision in crate::db_migrate::migrate_v119(&conn)? {
                tracing::warn!(
                    target: "thegn::db",
                    collision = %collision,
                    "pipeline roster issue alias is ambiguous; leaving the unprefixed identity unchanged"
                );
            }
        }
        if ver < 120 {
            let dropped = crate::db_migrate::migrate_v120(&conn)?;
            if dropped > 0 {
                tracing::warn!(
                    target: "thegn::db",
                    dropped,
                    "dropped ambiguous legacy undo marks keyed by sandbox paths"
                );
            }
        }
        crate::db_migrate::migrate_v121(&conn)?;
        crate::db_migrate::migrate_v123(&conn)?;
        crate::db_migrate::migrate_v124(&conn)?;
        crate::db_migrate::migrate_v125(&conn)?;
        crate::db_migrate::migrate_v126(&conn)?;
        crate::db_migrate::migrate_v127(&conn)?;
        crate::db_migrate::migrate_v128(&conn)?;
        crate::db_migrate::verify_v124_schema(&conn)?;
        crate::db_migrate::migrate_v129(&conn)?;
        crate::db_migrate::migrate_v130(&conn)?;
        crate::db_migrate::migrate_v132(&conn)?;
        crate::db_control::migrate_v133(&conn)?;
        crate::db_migrate::migrate_v135(&conn)?;
        crate::db_control::migrate_v136(&conn)?;
        crate::db_migrate::migrate_v137(&conn)?;
        crate::db_migrate::migrate_v138(&conn)?;
        crate::db_migrate::migrate_v140(&conn)?;
        crate::db_migrate::migrate_v141(&conn)?;
        // Gated on the tables, not only on `ver`: a native-client dev build
        // stamped v143 without them (see `ledger_tables_present`).
        if ver < 143 || !crate::db_model_proxy::ledger_tables_present(&conn)? {
            crate::db_model_proxy::migrate_v142(&conn)?;
            crate::db_model_proxy::migrate_v143(&conn)?;
        }
        crate::db_control::migrate_pairing_allow_topics(&conn)?;
        crate::db_control::migrate_control_idempotency(&conn)?;
        crate::db_migrate::migrate_v147(&conn)?;
        crate::db_migrate::migrate_v148(&conn)?;
        crate::db_migrate::migrate_v149(&conn)?;
        crate::db_lead_events::migrate_v149(&conn)?;
        crate::db_migrate::migrate_v151(&conn)?;
        if ver < SCHEMA_VERSION {
            crate::db_migrate::verify_v62_schema(&conn)?;
            crate::db_migrate::verify_v63_schema(&conn)?;
            crate::db_migrate::verify_v64_schema(&conn)?;
            crate::db_migrate::verify_v65_schema(&conn)?;
            crate::db_migrate::verify_v66_schema(&conn)?;
            crate::db_migrate::verify_v67_schema(&conn)?;
            crate::db_control::verify_v68_schema(&conn)?;
            crate::db_migrate::verify_v71_schema(&conn)?;
            crate::db_migrate::verify_v72_schema(&conn)?;
            crate::db_migrate::verify_v73_schema(&conn)?;
            crate::db_migrate::verify_v74_schema(&conn)?;
            crate::db_migrate::verify_v75_schema(&conn)?;
            crate::db_migrate::verify_v76_schema(&conn)?;
            crate::db_migrate::verify_v77_schema(&conn)?;
            crate::db_migrate::verify_v78_schema(&conn)?;
            crate::db_migrate::verify_v79_schema(&conn)?;
            crate::db_migrate::verify_v80_schema(&conn)?;
            crate::db_migrate::verify_v81_schema(&conn)?;
            crate::db_migrate::verify_v82_schema(&conn)?;
            crate::db_migrate::verify_v83_schema(&conn)?;
            crate::db_migrate::verify_v84_schema(&conn)?;
            crate::db_migrate::verify_v85_schema(&conn)?;
            crate::db_migrate::verify_v86_schema(&conn)?;
            crate::db_migrate::verify_v87_schema(&conn)?;
            crate::db_migrate::verify_v88_schema(&conn)?;
            crate::db_migrate::verify_v89_schema(&conn)?;
            crate::db_migrate::verify_v90_schema(&conn)?;
            crate::db_migrate::verify_v91_schema(&conn)?;
            crate::db_migrate::verify_v92_schema(&conn)?;
            crate::db_migrate::verify_v93_schema(&conn)?;
            crate::db_migrate::verify_v94_schema(&conn)?;
            crate::db_migrate::verify_v95_schema(&conn)?;
            crate::db_migrate::verify_v96_schema(&conn)?;
            crate::db_migrate::verify_v97_schema(&conn)?;
            crate::db_migrate::verify_v98_schema(&conn)?;
            crate::db_migrate::verify_v99_schema(&conn)?;
            crate::db_migrate::verify_v100_schema(&conn)?;
            crate::db_migrate::verify_v101_schema(&conn)?;
            crate::db_migrate::verify_v102_schema(&conn)?;
            crate::db_migrate::verify_v103_schema(&conn)?;
            crate::db_migrate::verify_v104_schema(&conn)?;
            crate::db_migrate::verify_v105_schema(&conn)?;
            crate::db_migrate::verify_v106_schema(&conn)?;
            crate::db_migrate::verify_v107_schema(&conn)?;
            crate::db_migrate::verify_v108_schema(&conn)?;
            crate::db_migrate::verify_v109_schema(&conn)?;
            crate::db_migrate::verify_v110_schema(&conn)?;
            crate::db_migrate::verify_v111_schema(&conn)?;
            crate::db_migrate::verify_v112_schema(&conn)?;
            crate::db_migrate::verify_v113_schema(&conn)?;
            crate::db_migrate::verify_v114_schema(&conn)?;
            crate::db_migrate::verify_v116_schema(&conn)?;
            crate::db_migrate::verify_v117_schema(&conn)?;
            crate::db_migrate::verify_v118_schema(&conn)?;
            crate::db_migrate::verify_v121_schema(&conn)?;
            crate::db_migrate::verify_v123_schema(&conn)?;
            crate::db_control::verify_v133_schema(&conn)?;
        }
        // v69 is an authority ledger, not an optional cache. Verify its full
        // shape even on the fast/current-version path so a malformed table can
        // never be treated as an admitted identity store.
        crate::db_migrate::verify_v69_schema(&conn)?;
        crate::db_migrate::verify_v121_schema(&conn)?;
        crate::db_migrate::verify_v123_schema(&conn)?;
        crate::db_migrate::verify_v132_schema(&conn)?;
        crate::db_migrate::verify_v140_schema(&conn)?;
        crate::db_migrate::verify_v141_schema(&conn)?;
        // v46: one-time cleanup of the spurious `process_failed` notification
        // pile that accrued while routine shell teardown (and unreapable /
        // relay-lost `None` exits) were mis-classified as failures — see
        // `event_bus::classify_process_exit`. Mark those unread rows read so the
        // sidebar's ⚠ badge + "process failed" attention hint clear immediately.
        // Gated on the pre-bump on-disk version so it runs exactly once — genuine
        // future task-failure alerts are never touched. Best-effort: the DB is a
        // cache, and a fresh DB simply matches zero rows.
        if ver < 46 {
            let _ = conn.execute(
                "UPDATE notifications SET read=1 WHERE kind='process_failed' AND read=0",
                [],
            );
        }
        // v57: one-time retirement of the `agent_attention` pile that accrued while
        // every OSC raised hand appended an inbox row (one per agent turn, and the
        // row never cleared when the user answered — see THE-68). Those rows are now
        // live state in `session_attention`. Mark the unread ones read so the inbox
        // and the ⚑/✋ counts start clean instead of carrying months of backlog.
        // Gated on the pre-bump on-disk version so it runs exactly once; a deliberate
        // `thegn notify push --kind agent_attention` raised after the upgrade is untouched.
        // Best-effort: the DB is a cache, and a fresh DB matches zero rows.
        if ver < 57 {
            let _ = conn.execute(
                "UPDATE notifications SET read=1 WHERE kind='agent_attention' AND read=0",
                [],
            );
        }
        // v58: one-time normalization of `agent_dispatches.dispatched_at_ms` rows
        // written while `put_agent_dispatch` stored `util::now()` (SECONDS) into a
        // column every reader treats as milliseconds — a fresh row rendered as ~20 671
        // days old. The write side was fixed; these rows never were. Gated on the
        // pre-bump on-disk version so it runs exactly once, and the predicate is
        // idempotent anyway (a scaled row is above the floor). The literal below is
        // `crate::issue::MS_EPOCH_FLOOR` — SQL cannot bind a Rust const, so the two
        // must be kept in step by hand. Best-effort: the DB is a cache, and a fresh
        // DB matches zero rows.
        if ver < 58 {
            let _ = conn.execute(
                "UPDATE agent_dispatches SET dispatched_at_ms = dispatched_at_ms * 1000 \
                 WHERE dispatched_at_ms > 0 AND dispatched_at_ms < 100000000000",
                [],
            );
        }
        // Stamp the schema version LAST — only now that the whole batch + every
        // `ver`-gated cleanup above has run. A crash before this point leaves the
        // OLD version on disk so the next open re-runs the (idempotent) steps
        // instead of skipping a migration that never completed.
        if ver < SCHEMA_VERSION {
            crate::db_migrate::verify_v124_schema(&conn)?;
            crate::db_migrate::verify_v125_schema(&conn)?;
            crate::db_migrate::verify_v126_schema(&conn)?;
            crate::db_migrate::verify_v127_schema(&conn)?;
            crate::db_migrate::verify_v128_schema(&conn)?;
            crate::db_migrate::verify_v129_schema(&conn)?;
            crate::db_migrate::verify_v130_schema(&conn)?;
            crate::db_migrate::verify_v132_schema(&conn)?;
            crate::db_control::verify_v133_schema(&conn)?;
            crate::db_migrate::verify_v134_schema(&conn)?;
            crate::db_migrate::verify_v135_schema(&conn)?;
            crate::db_control::verify_v136_schema(&conn)?;
            crate::db_migrate::verify_v137_schema(&conn)?;
            crate::db_migrate::verify_v138_schema(&conn)?;
            crate::db_migrate::verify_hibernations_v139_schema(&conn)?;
            crate::db_migrate::verify_v140_schema(&conn)?;
            crate::db_migrate::verify_v141_schema(&conn)?;
            crate::db_model_proxy::verify_v142_schema(&conn)?;
            crate::db_model_proxy::verify_v143_schema(&conn)?;
            crate::db_migrate::verify_v144_schema(&conn)?;
            crate::db_control::verify_pairing_allow_topics_schema(&conn)?;
            crate::db_control::verify_control_idempotency_schema(&conn)?;
            crate::db_migrate::verify_v147_schema(&conn)?;
            crate::db_migrate::verify_v148_schema(&conn)?;
            crate::db_migrate::verify_v149_schema(&conn)?;
            crate::db_lead_events::verify_v149_schema(&conn)?;
            crate::db_migrate::verify_v151_schema(&conn)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        if let Some(guard) = migration_guard.take() {
            guard.finish(&conn)?;
        }
        let mut db = Db {
            conn,
            schema_mismatch,
            startup_pruned_notifications: 0,
            _live: LiveHandle::new(),
            _slot: None,
            memory_uri: None,
            immutable_read_only: false,
        };
        // Full inits (fresh DB / migration) prune inline; the common fast-path
        // open skips this and relies on the once-per-process prune in `open()`.
        let pruned_notifications = db.startup_prune();
        db.startup_pruned_notifications = pruned_notifications;
        Ok(db)
    }

    /// Growth bounds for the tables nothing else ever deletes from. Best-effort — the DB
    /// is a cache and this must never gate open.
    ///
    /// - Read notifications are only ever marked (never deleted) by the inbox,
    ///   so without this the table grows monotonically on a long-lived install
    ///   (see `prune_notifications`). Read rows older than 30 days go; unread
    ///   alerts are always kept.
    /// - Attention acks: a table-size sweep, not a semantic — an ack is
    ///   *released* by a new episode (see `attention::ack_expired` for the one
    ///   time-based case), never by this. 90 days is well past any episode's
    ///   useful life.
    /// - Cached calendar events: a subscribed feed accumulates a year of
    ///   history per sync otherwise.
    /// - Session attention: a raised hand is lowered by an answer or by the
    ///   session ending, so a row still up a week later belongs to a session
    ///   that went away without either — a leak, not a demand.
    ///
    /// The whole prune is one immediate write transaction that gives up at
    /// once when another connection holds the write lock. Each statement used
    /// to wait out the connection's busy timeout on its own, so the first open
    /// of a process could stall for several timeouts in a row behind one
    /// writer. Skipping is still best-effort: the once-per-process flag is
    /// consumed even by a skipped attempt, so this process does not retry it;
    /// the next process to open the database tries again.
    ///
    /// Returns the number of expired read notifications the commit deleted,
    /// or zero when the prune was skipped or could not commit.
    fn startup_prune(&self) -> usize {
        let pruned = self.transaction_immediate_nowait(|db| {
            let pruned_notifications = db.prune_notifications(30 * 24 * 3600).unwrap_or_default();
            {
                use crate::store::NotificationStore as _;
                let _ = db.prune_attention_acks(90 * 24 * 3600); // best-effort: startup prune: growth bound on a disposable table; failure never fails an open
            }
            // A raised hand outliving its session by a week is a leak, not a demand.
            {
                use crate::store::NotificationStore as _;
                // best-effort: a growth bound on a disposable cache table, never a
                // reason to fail an open.
                let _ = db.prune_session_attention(7 * 24 * 3600);
            }
            // One-shot events that ended over a year ago go; recurrence masters
            // never do, since an old DTSTART still generates today's occurrences.
            {
                use crate::store::CalendarStore as _;
                let cutoff_ms = (crate::util::now() - 365 * 24 * 3600) * 1000;
                let _ = db.prune_calendar_events(cutoff_ms); // best-effort: startup prune: growth bound on a disposable table; failure never fails an open
            }
            Ok(pruned_notifications)
        });
        match pruned {
            Ok(pruned_notifications) => pruned_notifications,
            Err(error) => {
                // best-effort: the write lock was held, or the commit failed;
                // the tables are disposable caches and the next process prunes
                // them.
                tracing::debug!(target: "thegn::db", %error, "startup prune skipped");
                0
            }
        }
    }

    /// Expired read notifications deleted by this process's startup prune.
    pub fn startup_pruned_notifications(&self) -> usize {
        self.startup_pruned_notifications
    }

    pub(crate) fn map_share_row(r: &rusqlite::Row) -> rusqlite::Result<ShareRow> {
        Ok(ShareRow {
            worktree: r.get(0)?,
            local_port: r.get::<_, i64>(1)? as u16,
            provider: r.get(2)?,
            public_url: r.get(3)?,
            state: r.get(4)?,
            created_at: r.get(5)?,
            generation: crate::db_aux::decode_share_generation(r.get(6)?),
            owner: Self::share_owner_from(r.get_ref(7)?, r.get_ref(8)?),
        })
    }

    fn share_owner_from(
        pid: rusqlite::types::ValueRef<'_>,
        ticks: rusqlite::types::ValueRef<'_>,
    ) -> Option<crate::models::ShareOwner> {
        let rusqlite::types::ValueRef::Integer(pid) = pid else {
            return None;
        };
        let rusqlite::types::ValueRef::Integer(ticks) = ticks else {
            return None;
        };
        let pid = u32::try_from(pid).ok().filter(|pid| *pid != 0)?;
        let start_ticks = u64::try_from(ticks).ok()?;
        Some(crate::models::ShareOwner { pid, start_ticks })
    }

    pub(crate) fn map_forward_row(r: &rusqlite::Row) -> rusqlite::Result<ForwardRow> {
        Ok(ForwardRow {
            worktree: r.get(0)?,
            container_port: r.get::<_, i64>(1)? as u16,
            host_port: r.get::<_, i64>(2)? as u16,
            url: r.get(3)?,
            created_at: r.get(4)?,
        })
    }

    // --- notifications inbox -------------------------------------------------

    /// Delete read (`read=1`) notifications older than `older_than_secs`.
    /// Called on startup to keep the inbox table from growing unbounded — read
    /// rows are otherwise never deleted (only marked), so a long-lived install
    /// accumulates them forever (the v46 `process_failed` pile is the canonical
    /// example: those rows were marked read, not removed). Unread rows are never
    /// pruned regardless of age — an unacknowledged alert must survive. Returns
    /// the number of rows removed. Best-effort: the DB is a cache.
    pub fn prune_notifications(&self, older_than_secs: i64) -> Result<usize> {
        // NB: `created_at_ms` holds unix *seconds* despite the legacy name
        // (see `attention.rs`), and `put_notification` stamps it with
        // `util::now()` (seconds) — so the cutoff is a plain seconds subtraction.
        let cutoff = crate::util::now() - older_than_secs;
        crate::store::NotificationStore::expire_failures(
            self,
            crate::util::now() - crate::attention::FAILURE_ATTENTION_TTL_SECS,
        )?;
        let n = self.conn.execute(
            "DELETE FROM notifications WHERE read=1 AND created_at_ms < ?1",
            rusqlite::params![cutoff],
        )?;
        Ok(n)
    }

    pub(crate) fn notifications_query(
        &self,
        sql: &str,
        limit: usize,
    ) -> Result<Vec<crate::notification::Notification>> {
        // Push the cap into SQL so a bounded inbox open never materializes +
        // sorts the whole (monotonically-growing) table — the Rust-side
        // `out.len() >= limit` break below stays as a belt-and-suspenders guard.
        // A limit SQLite cannot hold as an integer (`usize::MAX`, the unread
        // feed, or any value above `i64::MAX`) means "no cap": leave the SQL
        // untouched. Formatting it would make SQLite parse the literal as a
        // REAL and fail the whole query with "datatype mismatch".
        let capped;
        let sql = match i64::try_from(limit) {
            Ok(limit) => {
                capped = format!("{sql} LIMIT {limit}");
                &capped
            }
            Err(_) => sql,
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let row = log_undecodable_notification_row(row, "list")?;
            if out.len() >= limit {
                break;
            }
            let kind = crate::db_notification::decode_notification_kind(&row.1);
            out.push(crate::notification::Notification {
                id: row.0,
                kind,
                source_ref: row.2,
                message: row.3,
                created_at_ms: row.4,
                read: row.5 != 0,
                worktree_path: row.6,
            });
        }
        Ok(out)
    }

    /// Shared implementation: unread (`read=0`) notifications with a non-empty
    /// worktree, grouped by worktree, where `kind` is one of `kinds`. Builds a
    /// `kind IN (?, …)` clause so a config priority remap reclassifies counts
    /// without touching stored rows.
    pub(crate) fn unread_counts_for_kinds(
        &self,
        kinds: &[&str],
    ) -> Result<std::collections::BTreeMap<String, usize>> {
        let mut counts = std::collections::BTreeMap::new();
        if kinds.is_empty() {
            return Ok(counts);
        }
        let placeholders = std::iter::repeat_n("?", kinds.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT worktree_path, COUNT(*) FROM notifications \
             WHERE read=0 AND worktree_path != '' AND kind IN ({placeholders}) \
             GROUP BY worktree_path"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(kinds.iter()), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let row = log_undecodable_notification_row(row, "unread_counts")?;
            counts.insert(row.0, row.1 as usize);
        }
        Ok(counts)
    }

    /// Run `f` inside a single DEFERRED SQLite transaction: commit on `Ok`, roll back
    /// on `Err` (the dropped transaction rolls back). Multi-statement writes
    /// (e.g. persisting a whole session's tab list) must use this so a crash
    /// mid-sequence can't leave a torn half-write — and batched writes pay one
    /// fsync instead of one per statement. Uses `unchecked_transaction`
    /// because `Db` methods take `&self`. SQLite has no nested BEGIN, so a call
    /// made while a transaction is already open joins it (like
    /// [`Db::transaction_immediate`]): the outer transaction commits or rolls
    /// back the whole unit. A closure that reads then writes under
    /// contention must use [`Db::transaction_immediate`]: upgrading a deferred
    /// read transaction can return SQLITE_BUSY without waiting for the busy
    /// handler.
    pub fn transaction<T>(&self, f: impl FnOnce(&Db) -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return f(self);
        }
        let tx = self.conn.unchecked_transaction()?;
        let out = f(self)?;
        tx.commit()?;
        Ok(out)
    }

    /// Run `f` with a write lock acquired before its first statement. Joins an
    /// existing transaction so store methods remain composable.
    pub fn transaction_immediate<T>(&self, f: impl FnOnce(&Db) -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return f(self);
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let out = f(self)?;
        tx.commit()?;
        Ok(out)
    }

    /// Like [`Db::transaction_immediate`], but a held write lock fails at once
    /// with SQLITE_BUSY instead of waiting out the busy timeout. For callers on
    /// the UI loop or the startup path, which must never stall on another
    /// process's writer and already fall back when the write fails.
    pub fn transaction_immediate_nowait<T>(&self, f: impl FnOnce(&Db) -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return f(self);
        }
        let previous_ms: i64 = self
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
        self.conn.busy_timeout(std::time::Duration::ZERO)?;
        let begun = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        );
        self.conn.busy_timeout(std::time::Duration::from_millis(
            u64::try_from(previous_ms).unwrap_or(5000),
        ))?;
        let tx = begun?;
        let out = f(self)?;
        tx.commit()?;
        Ok(out)
    }
}

/// Whether an error chain contains a transient SQLite busy/locked error.
pub fn is_transient_lock(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| {
                matches!(
                    code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
            })
    })
}

const RETRY_TRANSIENT_DELAYS_MS: [u64; 5] = [25, 50, 100, 200, 400];

/// Retry a launch-state DB operation when SQLite reports a transient busy/locked condition.
/// A failed attempt is retried only when it returned in under 200 ms, avoiding
/// another full busy-timeout wait after SQLite has already waited for a lock.
/// With the 5 s connection timeout and the configured retry delays, a call can
/// spend at most one timeout wait plus the short retries (about 6.8 s).
pub fn retry_transient<T>(f: impl FnMut() -> Result<T>) -> Result<T> {
    retry_transient_with(&RETRY_TRANSIENT_DELAYS_MS, std::thread::sleep, f)
}

fn retry_transient_with<T>(
    delays_ms: &[u64],
    mut sleep: impl FnMut(std::time::Duration),
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    use anyhow::Context;
    const QUICK_BUSY_RETRY: std::time::Duration = std::time::Duration::from_millis(200);

    let mut retries = 0;
    loop {
        let started = std::time::Instant::now();
        match f() {
            Ok(value) => return Ok(value),
            Err(error) if !is_transient_lock(&error) => return Err(error),
            Err(error) => {
                if started.elapsed() >= QUICK_BUSY_RETRY || retries == delays_ms.len() {
                    return Err(error).context(format!("still locked after {retries} retries"));
                }
                sleep(std::time::Duration::from_millis(delays_ms[retries]));
                retries += 1;
            }
        }
    }
}

/// A current-state read could not safely use the immutable view or join the WAL.
#[derive(Debug)]
pub enum ReadOnlyOpenError {
    /// A non-empty WAL exists without the SHM index needed to read it safely.
    WalWithoutIndex { path: PathBuf },
}

impl std::fmt::Display for ReadOnlyOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WalWithoutIndex { path } => write!(
                f,
                "state database at {} has an un-checkpointed write-ahead log but no shared-memory index; open thegn on it once to recover it",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ReadOnlyOpenError {}

fn wal_sidecar(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

fn shm_sidecar(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-shm");
    PathBuf::from(name)
}

/// Tighten the database file and any already-existing WAL/SHM sidecars to
/// owner-only. Missing files are ignored, and a symlink at a sidecar path is
/// not followed.
fn restrict_database_files_to_owner(path: &Path) {
    let _ = crate::fsperm::restrict_to_owner(path); // best-effort: hardening: a failed chmod must never block DB open
    for sidecar in [wal_sidecar(path), shm_sidecar(path)] {
        let _ = crate::fsperm::restrict_existing_regular_to_owner(&sidecar); // best-effort: hardening: a failed chmod must never block DB open
    }
}

/// Run the bounded semantic-file prune until it reaches the terminal slice.
/// Returning the error keeps the worker responsible for logging failures.
fn sweep_missing_semantic_files(db: &Db, batch: usize) -> Result<usize> {
    let mut after_rowid = 0;
    let mut total_scanned = 0;
    // The sweep is idempotent; killing it mid-run is safe and the next process
    // can clean the remaining rows.
    loop {
        let (scanned, next_rowid) = db.prune_missing_semantic_files(after_rowid, batch)?;
        total_scanned += scanned;
        if scanned == 0 {
            return Ok(total_scanned);
        }
        after_rowid = next_rowid;
    }
}

pub(crate) use crate::db_migrate::migrate_tab_layout_v6;
#[cfg(test)]
pub(crate) use crate::db_migrate::split_page_suffix;

#[cfg(test)]
#[path = "db_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "db_state_guard_tests.rs"]
mod state_guard_tests;

#[cfg(test)]
#[path = "db_bootstrap_lease_tests.rs"]
mod bootstrap_lease_tests;
