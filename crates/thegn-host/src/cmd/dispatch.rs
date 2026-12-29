//! `thegn dispatch <action>` — the durable agent-dispatch roster (THE-57).
//!
//! The roster (`agent_dispatches`) is the ledger a supervisor agent resumes
//! from after a crash: which issue is being worked in which worktree by which
//! agent, and each row's status. These verbs read and advance it directly
//! against the local SQLite cache (no daemon needed), the same way `thegn wt
//! list` / `thegn merge` read their tables. The status column is a **closed,
//! parseable set** ([`thegn_core::issue::AgentDispatchStatus`]); `set-status`
//! writes it through the typed value, and `list` coerces any legacy/unknown
//! stored string to `unknown` rather than failing the read.
//!
//! `put` appends a row, including the v56 pipeline columns
//! (`stage`/`parent`/`session`/`artifact`). Those are **structure, not
//! judgment**: thegn stores, groups and renders them, and no code path here
//! advances a stage — that is the supervising agent's call.
//!
//! The run-completion contract (THE-76) adds the mechanism around that
//! judgment: `verify` asks git whether a row's handoff artifact is real, the
//! `set-status done` gate refuses an unverifiable completion unless
//! `--force` is given, and `wait` blocks on an active row's daemon session —
//! all reads of local state, never stage transitions.

use anyhow::Result;
use std::collections::HashMap;
use thegn_core::config::Config;
use thegn_core::db::{Db, DispatchNoteQuotaExceeded, LeadProof, NoteQuotaKind};
use thegn_core::issue::{AgentDispatch, AgentDispatchStatus, DispatchNote, NewDispatch};
use thegn_core::outln;
use thegn_core::pipeline_chunk;
use thegn_core::pipeline_reap;
use thegn_core::pipeline_report;
use thegn_core::pipeline_run::{self, WaitTarget};
use thegn_core::store::NotificationStore;
#[path = "dispatch_gate.rs"]
pub(crate) mod gate;

/// Bound the active roster rows examined by the CLI reaper.
const CLI_REAP_ROW_LIMIT: usize = 4096;
const ACTIVE_STATUSES: [AgentDispatchStatus; 5] = [
    AgentDispatchStatus::Queued,
    AgentDispatchStatus::Spawning,
    AgentDispatchStatus::Running,
    AgentDispatchStatus::WaitingHuman,
    AgentDispatchStatus::PrOpen,
];

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List the dispatch roster (newest first).
    List {
        /// Only active rows (queued / spawning / running / waiting_human /
        /// pr_open), including parked rows protected from redispatch.
        #[arg(long)]
        active: bool,
        /// Rows per history page (newest first; default 2048, at most 4096).
        #[arg(long, conflicts_with = "active", value_parser = clap::value_parser!(u64).range(1..=4096))]
        limit: Option<u64>,
        /// Show rows older than this row id (the cursor a truncated page prints).
        #[arg(long, conflicts_with = "active")]
        before: Option<i64>,
        /// Emit JSON instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Append a row to the roster: this agent is working this issue in this
    /// worktree. The pipeline columns (`--stage`/`--parent`/`--session`/
    /// `--artifact`) are the supervising agent's own bookkeeping — thegn stores
    /// and renders them and never advances a stage itself.
    Put {
        /// Tracker issue id (`"<provider>:<key>"`, e.g. `linear:THE-57`).
        issue_id: String,
        /// The worktree the agent works in (path).
        worktree_path: String,
        /// An `[[agents]]`/`[[tools]]` name (or a provider id).
        agent_name: String,
        /// The `[[pipeline.stages]]` step this row is (e.g. `architect`).
        #[arg(long)]
        stage: Option<String>,
        /// The roster row this one was chunked out of (see `dispatch list`).
        #[arg(long)]
        parent: Option<i64>,
        /// The daemon session running it (see `thegn session open`), so a pane
        /// exit stamps THIS row and not a sibling stage's.
        #[arg(long)]
        session: Option<String>,
        /// Path to the handoff artifact. A pipeline row's handoff is
        /// `.thegn/pipeline/<provider-and-issue>/<stage>/<row>.md`; it is assigned
        /// automatically; `--artifact` is refused together with `--stage`.
        #[arg(long)]
        artifact: Option<String>,
        /// The chunk file this row dispatches under (`.thegn/pipeline/<ISSUE>/
        /// code/chunk-N.md`), whose `files:` frontmatter is the row's scope.
        /// The gate prepares its scope before admission and compares it with
        /// active siblings' admitted snapshots. A legacy sibling without a
        /// snapshot blocks admission until finished, abandoned, or overridden.
        /// Follow-up (release note): session moves and resumes of legacy rows
        /// can also leave snapshots NULL until those writers propagate scope.
        #[arg(long)]
        chunk: Option<String>,
        /// Dispatch even though the chunk-scope gate refused (a scope
        /// collision or an unmet `after:`). Chunk overrides also require
        /// `--force-reason`; the incoming scope still must be prepared and is
        /// recorded. Without `--chunk`, `--force` is refused.
        #[arg(long)]
        force: bool,
        /// Why a chunk put overrides its gate. Requires `--chunk --force`.
        #[arg(long, value_name = "REASON")]
        force_reason: Option<String>,
        /// The Lead lease this roster mutation is made under. Requires `--owner`
        /// and `--lease-gen`.
        #[arg(
            long,
            value_name = "NAME",
            requires_all = ["owner", "lease_gen"],
            conflicts_with = "admin"
        )]
        lease: Option<String>,
        /// The owner id holding `--lease`.
        #[arg(long, value_name = "ID", requires = "lease")]
        owner: Option<String>,
        /// Required with `--lease`; use the generation printed by `dispatch lease acquire`.
        #[arg(long, value_name = "GEN", requires = "lease", value_parser = clap::value_parser!(i64).range(1..))]
        lease_gen: Option<i64>,
        /// Manual roster administration: skip the lease check and record `--why`.
        #[arg(long, requires = "why")]
        admin: bool,
        /// Audit reason for manual roster administration.
        #[arg(long, value_name = "REASON", requires = "admin")]
        why: Option<String>,
        /// Emit the created row as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Reconcile active rows against reality: which ones still have a live
    /// worker, which finished, and which died without handing anything off.
    ///
    /// This is the join a supervisor otherwise does by hand across three
    /// places — the roster, the daemon's live sessions, and each row's
    /// artifact in git. Dry-run by default; `--apply` performs only the
    /// unambiguous transitions. A row whose artifact IS committed but which
    /// filed no report is never closed automatically: that one needs a person.
    /// A tracked run with no stage or artifact is decided by its exit code, and
    /// is parked in `waiting_human` when no code was observed.
    Reap {
        /// Perform the unambiguous transitions instead of only reporting them.
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
    /// Claim a slot and append the row in ONE atomic step — the safe
    /// alternative to `list` + judgment + `put`, which races with another
    /// monitor and with your own restart.
    ///
    /// Refuses when an equivalent row is already open (same issue/stage/
    /// worktree/artifact) or when the stage's `concurrency` budget is full.
    /// Rows whose worker has EXITED but which nobody closed still occupy their
    /// slot — that is deliberate: they are unreconciled work, not free capacity.
    Claim {
        /// Tracker issue id (`"<provider>:<key>"`, e.g. `linear:THE-57`).
        issue_id: String,
        /// The worktree the agent works in (path).
        worktree_path: String,
        /// An `[[agents]]`/`[[tools]]` name (or a provider id).
        agent_name: String,
        /// The `[[pipeline.stages]]` step this row is (e.g. `architect`). Its
        /// configured `concurrency` is the budget enforced here.
        #[arg(long)]
        stage: String,
        /// Path to the handoff artifact this row will produce. A pipeline
        /// row's handoff is `.thegn/pipeline/<provider-and-issue>/<stage>/<row>.md`; it is
        /// assigned automatically; `--artifact` is always refused here (a
        /// claim is a pipeline row).
        #[arg(long, hide = true)]
        artifact: Option<String>,
        /// The roster row this one was chunked out of.
        #[arg(long)]
        parent: Option<i64>,
        /// The chunk file this row dispatches under.
        #[arg(long)]
        chunk: Option<String>,
        /// Create the row even though it duplicates an open one. Requires a
        /// reason, which is recorded as an audit note on the new row.
        #[arg(long, value_name = "REASON")]
        allow_duplicate: Option<String>,
        /// Explicitly authorize a chunk scope overlap. Requires and records a
        /// non-empty reason; session open never exposes this override.
        #[arg(long, value_name = "REASON")]
        allow_scope_overlap: Option<String>,
        /// The Lead lease this mutation is made under. Requires `--owner` and
        /// `--lease-gen`.
        #[arg(
            long,
            value_name = "NAME",
            requires_all = ["owner", "lease_gen"],
            conflicts_with = "admin"
        )]
        lease: Option<String>,
        /// The owner id holding `--lease`.
        #[arg(long, value_name = "ID", requires = "lease")]
        owner: Option<String>,
        /// Required with `--lease`; use the generation printed by `dispatch lease acquire`.
        #[arg(long, value_name = "GEN", requires = "lease", value_parser = clap::value_parser!(i64).range(1..))]
        lease_gen: Option<i64>,
        /// Manual roster administration: skip the lease check and record `--why` on the row.
        #[arg(long, requires = "why")]
        admin: bool,
        /// Audit reason for manual roster administration.
        #[arg(long, value_name = "REASON", requires = "admin")]
        why: Option<String>,
        /// Emit the created row (or the refusal) as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Take, renew, release or inspect the pipeline monitor lease — the guard
    /// that stops two Leads driving one pipeline and filling the same slots.
    ///
    /// Acquire contention exits 2 with JSON `acquired: false` and a holder;
    /// CLI argument errors also exit 2 but have no JSON. Invalid name/owner or
    /// storage errors exit 1. Renew exits 1 for missing, replaced or expired
    /// leases. Release always exits 0 and reports released, missing, replaced
    /// or expired; show reports free, live or expired. Acquire prints a
    /// generation to pass as `--lease-gen` on fenced Lead mutations.
    Lease {
        /// What to do: `acquire` | `renew` | `release` | `show`.
        action: String,
        /// Who is asking (a stable non-whitespace printable ASCII token, at most 128 bytes).
        #[arg(long)]
        owner: Option<String>,
        /// Lease lifetime in seconds (5–86400); renew before it lapses. Out-of-range values are refused before any write.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(i64).range(thegn_core::db::MIN_LEASE_TTL_SECS..=thegn_core::db::MAX_LEASE_TTL_SECS))]
        ttl: i64,
        /// The issue id whose pipeline lease is addressed; aliases map to the same repository-scoped lease.
        #[arg(long)]
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Advance one dispatch's status through the checked transition table.
    /// Marking a row `done` is gated: when the
    /// row carries an artifact, it must exist and be committed and unchanged
    /// in `HEAD` (a session exiting is not a handoff — see `dispatch verify`).
    /// `failed`/`abandoned`/`merged` are gated only by the transition table;
    /// recording a legal bad outcome must always be possible.
    SetStatus {
        /// The dispatch row id (see `dispatch list`).
        id: i64,
        /// A member of the closed set: queued | spawning | running |
        /// waiting_human | pr_open | merged | landed | superseded | abandoned |
        /// keep | done | failed.
        status: String,
        /// Record `done` even when the artifact gate refuses it. Requires
        /// --why; the reason is stored on the row and shown by list/status.
        #[arg(long)]
        force: bool,
        /// Why — required with --force and stored on the row; otherwise it is
        /// recorded as a note. Strongly wanted for a bad
        /// outcome: 40 of the last run's 45 failed/abandoned rows recorded no
        /// reason at all, which is what made the roster unreadable after the
        /// fact. Otherwise optional: recording a bad outcome must always be
        /// possible (see `set_status`).
        #[arg(long)]
        why: Option<String>,
        /// The Lead lease this mutation is made under. Requires `--owner` and
        /// `--lease-gen`.
        #[arg(
            long,
            value_name = "NAME",
            requires_all = ["owner", "lease_gen"],
            conflicts_with = "admin"
        )]
        lease: Option<String>,
        /// The owner id holding `--lease`.
        #[arg(long, value_name = "ID", requires = "lease")]
        owner: Option<String>,
        /// Required with `--lease`; use the generation printed by `dispatch lease acquire`.
        #[arg(long, value_name = "GEN", requires = "lease", value_parser = clap::value_parser!(i64).range(1..))]
        lease_gen: Option<i64>,
        /// Manual roster administration: skip the lease check and record `--why` on the row.
        #[arg(long, requires = "why", conflicts_with = "lease")]
        admin: bool,
        #[arg(long)]
        json: bool,
    },
    /// Report whether a row's handoff artifact is real — present in the row's
    /// worktree, committed in `HEAD`, and unchanged at that path.
    /// Exit 0 when it is; exit 2 (retryable) with the reasons when not. Reads
    /// only — the verdict is the supervisor's judgment.
    Verify {
        /// The dispatch row id (see `dispatch list`).
        id: i64,
        /// Emit the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the repo's merge-queue gate on a pipeline row's committed HEAD in
    /// the isolated gate worktree and record a trusted, commit-bound
    /// attestation (Lead-only). This explicit verb runs even when
    /// `[merge_queue].gate_on = false`; automatic folds then hold for a
    /// matching trusted attestation instead of landing ungated.
    Gate {
        /// The dispatch row id (see `dispatch list`).
        id: i64,
        /// Emit the attestation as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Block until an active roster row's daemon session exits (the supervisor
    /// wake primitive). A session that already exited answers immediately from
    /// the daemon's tombstone; one reaped past the tombstone TTL reports as
    /// gone. Exit 0 on the wake, 2 (retryable) on timeout.
    ///
    /// `--rows 12,13,14 --all` is the join: it returns only once every listed
    /// row's session has exited and reports each row's exit status. A timeout
    /// exits 2 and lists the rows still running.
    Wait {
        /// The roster row to wait on (see `dispatch list`).
        #[arg(long)]
        row: Option<i64>,
        /// Wait on every spawning/running row that carries a session — the
        /// default when neither flag is given; the first exit wakes.
        #[arg(long, conflicts_with = "row")]
        any: bool,
        /// The roster rows to join, comma-separated; needs `--all`. A row
        /// that already finished counts as exited; an unknown row is refused
        /// before any waiting starts.
        #[arg(
            long,
            value_delimiter = ',',
            requires = "all",
            conflicts_with_all = ["row", "any"]
        )]
        rows: Vec<i64>,
        /// Wait until every row in `--rows` has exited, not just the first.
        #[arg(long, requires = "rows", conflicts_with_all = ["row", "any"])]
        all: bool,
        /// Milliseconds before giving up (exit 2). Omit to wait forever.
        #[arg(long)]
        timeout: Option<i64>,
        /// Emit the wake (or the timeout) as JSON.
        #[arg(long)]
        json: bool,
    },
    /// File the worker's structured handoff report on a roster row (THE-88):
    /// verdict, commits, unverified, findings, and next hints. The Lead reads
    /// this instead of re-reading the artifact. Last write wins; the report
    /// is a pointer-summary, the artifact stays in git. Empty/oversize text
    /// is refused by the core policy.
    Report {
        /// The dispatch row id (see `dispatch list`).
        id: i64,
        /// The report body. Trimmed; must be 1..=16_384 chars.
        #[arg(long)]
        text: String,
        /// Emit the write as JSON (`{ "id", "report", "bytes" }`).
        #[arg(long)]
        json: bool,
    },
    /// Append a progress note to a row's queue (THE-88): one line of context
    /// the supervisor reads on demand via `dispatch status --since`. Trimmed;
    /// must be 1..=4_096 chars.
    Note {
        /// The dispatch row id (see `dispatch list`).
        id: i64,
        /// The note body. Trimmed; must be 1..=4_096 chars.
        #[arg(long)]
        text: String,
        /// Emit the write as JSON (`{ "id", "note_id", "created_at_ms" }`).
        #[arg(long)]
        json: bool,
    },
    /// The on-demand status summary (THE-88, `/btw`). Without `row`: active
    /// rows only (or every row with `--all`); with `row`: that row's report
    /// verbatim plus the notes since `--since` (default: all, capped at the
    /// last 20).
    Status {
        /// A specific row id to read (the report verbatim + notes since
        /// `--since`). Refused when the id is unknown.
        row: Option<i64>,
        /// Only notes with `created_at_ms > since` count (epoch-ms; matches
        /// `dispatched_at_ms` and the note stamp). The row's report is always
        /// shown in full.
        #[arg(long)]
        since: Option<i64>,
        /// Include every row (terminals too), not just active ones.
        #[arg(long)]
        all: bool,
        /// Rows per history page (newest first; default 2048, at most 4096).
        #[arg(long, requires = "all", conflicts_with = "row", value_parser = clap::value_parser!(u64).range(1..=4096))]
        limit: Option<u64>,
        /// Show rows older than this row id (the cursor a truncated page prints).
        #[arg(long, requires = "all", conflicts_with = "row")]
        before: Option<i64>,
        /// Emit as JSON (one digest array; row mode adds a `notes` array).
        #[arg(long)]
        json: bool,
    },
    /// Stage everything in a finished worker's worktree and commit it with the
    /// message in `--msg-file` plus any `--trailer` lines (THE-1972). A
    /// formatter hook that rewrites files and fails the first attempt is
    /// retried once after re-staging. Refuses a row whose worker still runs.
    Commit {
        /// The dispatch row id (see `dispatch list`).
        id: i64,
        /// File holding the commit message (must be non-empty).
        #[arg(long)]
        msg_file: std::path::PathBuf,
        /// A trailer to append, `Key: value` (repeatable; duplicates of lines
        /// already in the message are skipped).
        #[arg(long)]
        trailer: Vec<String>,
        /// Emit `{committed, sha, retried}` as JSON.
        #[arg(long)]
        json: bool,
    },
}

pub(crate) const DISPATCH_CAPABILITY_ENV: &str = "THEGN_DISPATCH_CAPABILITY";

#[derive(PartialEq, Eq)]
enum WorkerRoute {
    Local,
    ViaDaemon(String),
    Refused(&'static str),
}

impl std::fmt::Debug for WorkerRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => f.write_str("Local"),
            Self::ViaDaemon(_) => f.write_str("ViaDaemon(<redacted>)"),
            Self::Refused(verb) => f.debug_tuple("Refused").field(verb).finish(),
        }
    }
}

fn worker_route(action: &Action, token: Option<&str>) -> WorkerRoute {
    let Some(token) = token else {
        return WorkerRoute::Local;
    };
    match action {
        Action::Report { .. } | Action::Note { .. } => WorkerRoute::ViaDaemon(token.to_owned()),
        Action::Claim { .. } => WorkerRoute::Refused("claim"),
        Action::Put { .. } => WorkerRoute::Refused("put"),
        Action::SetStatus { .. } => WorkerRoute::Refused("set-status"),
        Action::Lease { .. } => WorkerRoute::Refused("lease"),
        Action::Gate { .. } => WorkerRoute::Refused("gate"),
        Action::Commit { .. } => WorkerRoute::Refused("commit"),
        Action::Reap { apply: true, .. } => WorkerRoute::Refused("reap --apply"),
        Action::List { .. }
        | Action::Reap { apply: false, .. }
        | Action::Verify { .. }
        | Action::Wait { .. }
        | Action::Status { .. } => WorkerRoute::Local,
    }
}

#[derive(Debug)]
struct WorkerCapabilityRefusal {
    verb: &'static str,
}

impl std::fmt::Display for WorkerCapabilityRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`thegn dispatch {}` is a supervisor verb and is refused under a worker dispatch capability",
            self.verb
        )
    }
}

impl std::error::Error for WorkerCapabilityRefusal {}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    run_with_db(cfg, action, None)
}

fn run_with_db(cfg: &Config, action: Action, db_override: Option<&Db>) -> Result<()> {
    fn worker_write_via_daemon(cfg: &Config, action: Action, token: String) -> Result<()> {
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(async {
            let client = crate::cmd::session::connect(cfg).await?;
            match action {
                Action::Report { id, text, json } => {
                    let worktree = crate::cmd::resolve_worktree(None);
                    let text = crate::cmd::scrub::scrub_outgoing(cfg, &worktree, "report", &text)?;
                    let validated = pipeline_report::report_text(&text)
                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                    let reply = client
                        .dispatch_report(
                            id,
                            &thegn_svc::control::DispatchWorkerWriteReq {
                                text: validated.clone(),
                                token,
                            },
                        )
                        .await?;
                    print_report_outcome(
                        reply.id,
                        &validated,
                        reply.pass_without_gate_evidence,
                        json,
                    )?;
                }
                Action::Note { id, text, json } => {
                    let validated = pipeline_report::note_text(&text)
                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                    let reply = client
                        .dispatch_note(
                            id,
                            &thegn_svc::control::DispatchWorkerWriteReq {
                                text: validated.clone(),
                                token,
                            },
                        )
                        .await?;
                    if json {
                        super::emit_json(&serde_json::json!({
                            "id": id,
                            "note": validated,
                            "note_id": reply.note_id,
                            "created_at_ms": reply.created_at_ms,
                        }))?;
                    } else {
                        outln!(
                            "note recorded on dispatch {} ({} chars)",
                            id,
                            validated.chars().count()
                        );
                    }
                }
                _ => unreachable!("worker route only sends report or note"),
            }
            Ok(())
        })
    }
    let token = std::env::var_os(DISPATCH_CAPABILITY_ENV);
    let token_text = token.as_ref().map(|value| value.to_str().unwrap_or(""));
    match worker_route(&action, token_text) {
        WorkerRoute::Refused(verb) => return Err(WorkerCapabilityRefusal { verb }.into()),
        WorkerRoute::ViaDaemon(token) => return worker_write_via_daemon(cfg, action, token),
        WorkerRoute::Local => {}
    }
    match action {
        Action::List {
            active,
            limit,
            before,
            json,
        } => list(active, HistoryPage::from_args(limit, before)?, json),
        Action::Reap { apply, json } => reap(cfg, apply, json),
        Action::Claim {
            issue_id,
            worktree_path,
            agent_name,
            stage,
            artifact,
            parent,
            chunk,
            allow_duplicate,
            allow_scope_overlap,
            lease,
            owner,
            lease_gen,
            admin,
            why,
            json,
        } => {
            refuse_stage_artifact_override(Some(&stage), artifact.as_deref())?;
            let (issue_id, worktree_path) = dispatch_identity(&issue_id, &worktree_path)?;
            claim(
                cfg,
                &issue_id,
                &worktree_path,
                &agent_name,
                &stage,
                artifact.as_deref(),
                parent,
                chunk.as_deref(),
                allow_duplicate.as_deref(),
                allow_scope_overlap.as_deref(),
                lead_proof(
                    lease.as_deref(),
                    owner.as_deref(),
                    admin,
                    why.as_deref(),
                    lease_gen,
                ),
                json,
            )
        }
        Action::Lease {
            action,
            owner,
            ttl,
            name,
            json,
        } => lease(&action, owner.as_deref(), ttl, &name, json),
        Action::Put {
            issue_id,
            worktree_path,
            agent_name,
            stage,
            parent,
            session,
            artifact,
            chunk,
            force,
            force_reason,
            lease,
            owner,
            lease_gen,
            admin,
            why,
            json,
        } => {
            refuse_stage_artifact_override(stage.as_deref(), artifact.as_deref())?;
            check_put_force_flags(chunk.is_some(), force, force_reason.as_deref())?;
            let (issue_id, worktree_path) = dispatch_identity(&issue_id, &worktree_path)?;
            let opened_db;
            let db = match db_override {
                Some(db) => db,
                None => {
                    opened_db = Db::open()?;
                    &opened_db
                }
            };
            check_parent_stage_before_admission(
                db,
                &cfg.pipeline.stage_names(),
                parent,
                stage.as_deref(),
            )?;
            let proof = lead_proof(
                lease.as_deref(),
                owner.as_deref(),
                admin,
                why.as_deref(),
                lease_gen,
            );
            if let Some(chunk_path) = chunk.as_deref() {
                let name = stage.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("a chunk-bearing dispatch put requires --stage so admission can enforce that stage's capacity")
                })?;
                let limit = cfg.pipeline.stage(name).map(|s| s.concurrency).ok_or_else(|| {
                    anyhow::anyhow!("unknown pipeline stage {name:?}; configure it before putting a chunk dispatch")
                })?;
                let row = match claim_chunk_put(
                    db,
                    NewDispatch {
                        issue_id: &issue_id,
                        worktree_path: &worktree_path,
                        agent_name: &agent_name,
                        stage: stage.as_deref(),
                        parent_id: parent,
                        session_id: session.as_deref(),
                        artifact_path: artifact.as_deref(),
                        chunk_path: Some(chunk_path),
                    },
                    limit,
                    if force { force_reason.as_deref() } else { None },
                    proof,
                ) {
                    Ok(row) => row,
                    Err(error) => {
                        if json
                            && error
                                .downcast_ref::<thegn_core::db::LeadLeaseConflict>()
                                .is_some()
                        {
                            super::emit_json(
                                &serde_json::json!({"granted": false, "reason": error.to_string(), "error": "lead_lease"}),
                            )?;
                        }
                        return Err(error);
                    }
                };
                if json {
                    let mut v = serde_json::to_value(&row)?;
                    if force {
                        v["forced"] = serde_json::json!(true);
                    }
                    if let Some(reason) = force_reason {
                        v["force_reason"] = serde_json::json!(reason);
                    }
                    return super::emit_json(&v);
                }
                if force {
                    outln!(
                        "dispatch {} → {} (forced: {})",
                        row.id,
                        row.status.as_str(),
                        force_reason.unwrap_or_default()
                    );
                } else {
                    outln!("dispatch {} → {}", row.id, row.status.as_str());
                }
                return Ok(());
            }
            let row = match put_led(
                db,
                NewDispatch {
                    issue_id: &issue_id,
                    worktree_path: &worktree_path,
                    agent_name: &agent_name,
                    stage: stage.as_deref(),
                    parent_id: parent,
                    session_id: session.as_deref(),
                    artifact_path: artifact.as_deref(),
                    chunk_path: chunk.as_deref(),
                },
                proof,
            ) {
                Ok(row) => row,
                Err(error) => {
                    if json
                        && error
                            .downcast_ref::<thegn_core::db::LeadLeaseConflict>()
                            .is_some()
                    {
                        super::emit_json(
                            &serde_json::json!({"granted": false, "reason": error.to_string(), "error": "lead_lease"}),
                        )?;
                    }
                    return Err(error);
                }
            };
            if json {
                return super::emit_json(&serde_json::to_value(&row)?);
            }
            outln!("dispatch {} → {}", row.id, row.status.as_str());
            Ok(())
        }
        Action::SetStatus {
            id,
            status,
            force,
            why,
            lease,
            owner,
            lease_gen,
            admin,
            json,
        } => set_status(
            id,
            &status,
            force,
            why.as_deref(),
            lead_proof(
                lease.as_deref(),
                owner.as_deref(),
                admin,
                why.as_deref(),
                lease_gen,
            ),
            json,
        ),
        Action::Verify { id, json } => verify(id, json),
        Action::Commit {
            id,
            msg_file,
            trailer,
            json,
        } => crate::cmd::dispatch_commit::run(cfg, id, &msg_file, &trailer, json),
        Action::Gate { id, json } => gate::run(cfg, id, json),
        Action::Wait {
            rows,
            all: true,
            timeout,
            json,
            ..
        } => wait_all(cfg, &rows, timeout, json),
        Action::Wait {
            row,
            any,
            timeout,
            json,
            ..
        } => wait(cfg, row, any, timeout, json),
        Action::Report { id, text, json } => report(cfg, id, &text, json),
        Action::Note { id, text, json } => note(id, &text, json),
        Action::Status {
            row,
            since,
            all,
            limit,
            before,
            json,
        } => status(
            row,
            since,
            all,
            HistoryPage::from_args(limit, before)?,
            json,
        ),
    }
}

/// Insert one roster row and read it back. Split from the clap arm (and taking
/// an explicit `&Db`) so the insert is testable against an isolated database —
/// `Db::open()` would hit the developer's live state.
fn put_led(db: &Db, new: NewDispatch<'_>, proof: LeadProof<'_>) -> Result<AgentDispatch> {
    let id = db.put_dispatch_with_parent_check_led(new, proof)?;
    db.get_dispatch(id)?
        .ok_or_else(|| anyhow::anyhow!("dispatch {id} vanished after insert"))
}

fn check_parent_stage_before_admission(
    db: &Db,
    stage_order: &[String],
    parent_id: Option<i64>,
    child_stage: Option<&str>,
) -> Result<()> {
    let Some(parent_id) = parent_id else {
        return Ok(());
    };
    let Some(parent) = db.get_dispatch(parent_id)? else {
        return Ok(());
    };
    if let Err(conflict) =
        thegn_core::db::check_parent_stage(stage_order, parent.stage.as_deref(), child_stage)
    {
        return Err(anyhow::Error::new(thegn_core::db::ParentDispatchConflict {
            parent_id,
            reason: conflict.reason,
        }));
    }
    Ok(())
}

#[cfg(test)]
fn put(db: &Db, new: NewDispatch<'_>) -> Result<AgentDispatch> {
    put_led(db, new, LeadProof::Unbound)
}

/// Test-only assertion helper for the existing `pipeline_chunk` overlap and
/// `after:` semantics. Production dispatches use prepared scope facts and the
/// transactional admission below; this helper is deliberately not a creation
/// path.
#[cfg(test)]
fn chunk_gate(
    db: &Db,
    worktree: &str,
    issue_id: &str,
    chunk_path: &str,
    force: bool,
) -> Result<()> {
    if force {
        // Mirrors the historical gate's broad override for regression tests.
        return Ok(());
    }
    let body = read_chunk_file(worktree, chunk_path).map_err(|e| {
        anyhow::anyhow!(
            "chunk file {chunk_path} is not readable in {worktree}: {e} — fix the --chunk path, \
             or drop the flag to dispatch without a scope"
        )
    })?;
    let scope = pipeline_chunk::parse_frontmatter(&body).map_err(|e| {
        anyhow::anyhow!(
            "chunk file {chunk_path} is not a valid scope ({e}) — fix the frontmatter, \
             or --force to dispatch anyway"
        )
    })?;

    // Siblings of the new row: same issue, same worktree, carrying a chunk
    // path. Terminal rows leave the gate's picture entirely — `done` feeds
    // the after-set, the other terminals are simply history.
    let rows = db.list_dispatches()?;
    let mut active_scopes: Vec<pipeline_chunk::ActiveScope> = Vec::new();
    let mut done: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in &rows {
        let Some(sibling_path) = r
            .chunk_path
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        else {
            continue;
        };
        if r.issue_id != issue_id || r.worktree_path != worktree {
            continue;
        }
        let name = chunk_name(sibling_path).to_string();
        if r.status == AgentDispatchStatus::Done {
            done.insert(name);
            continue;
        }
        if !r.status.is_active() {
            continue;
        }
        // An active row with a chunk path must have an established scope.
        // Failing closed gives the operator an actionable row/path instead
        // of silently treating unknown ownership as empty.
        let sibling_body = read_chunk_file(&r.worktree_path, sibling_path).map_err(|e| {
            anyhow::anyhow!(
                "active sibling row {} has unreadable scope at {}: {e}",
                r.id,
                sibling_path
            )
        })?;
        let files = pipeline_chunk::parse_frontmatter(&sibling_body)
            .map_err(|e| {
                anyhow::anyhow!(
                    "active sibling row {} has invalid scope at {}: {e}",
                    r.id,
                    sibling_path
                )
            })?
            .files;
        active_scopes.push(pipeline_chunk::ActiveScope {
            row: r.id,
            name,
            files,
        });
    }

    // Both axes are computed even when the verdict short-circuits, so a
    // mixed problem (a collision AND an unmet after) is refused in one
    // message that names everything.
    let conflicts = match pipeline_chunk::verdict(&scope, &active_scopes, &done) {
        pipeline_chunk::ScopeVerdict::Ok => Vec::new(),
        pipeline_chunk::ScopeVerdict::Conflict { overlaps } => overlaps,
        pipeline_chunk::ScopeVerdict::Unknown(error) => {
            anyhow::bail!("chunk scope matching refused: {error:?}")
        }
        pipeline_chunk::ScopeVerdict::UnmetAfter(_) => Vec::new(),
    };
    let unmet = pipeline_chunk::after_unmet(&scope.after, &done);

    let mut lines: Vec<String> = Vec::new();
    let new_name = chunk_name(chunk_path);
    for (idx, pairs) in conflicts {
        let sib = &active_scopes[idx];
        for (mine, theirs) in pairs {
            lines.push(format!(
                "{new_name} vs {}: {mine} collides with {theirs} (active row {})",
                sib.name, sib.row
            ));
        }
    }
    for name in &unmet {
        // The refusal names the chunk AND its row status: the row holding
        // that chunk name for this issue+worktree, whatever its state.
        let holder = rows.iter().find(|r| {
            r.chunk_path
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .is_some_and(|c| chunk_name(c) == name)
                && r.issue_id == issue_id
                && r.worktree_path == worktree
        });
        let detail = match holder {
            Some(r) => format!("row {}: {}", r.id, r.status.as_str()),
            None => "no dispatch row for it".to_string(),
        };
        lines.push(format!("after {name} is not done ({detail})"));
    }
    if lines.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "chunk scope gate refused {chunk_path}:\n  - {}\nresolve the overlap in the chunk's \
         files:/overlaps:/after: frontmatter, or --force to dispatch anyway",
        lines.join("\n  - ")
    );
}

/// Validate and resolve a repository-relative chunk path, then read a bounded
/// regular file without following its final component. Admission callers fail
/// closed on a new or active sibling read failure; display enrichment may omit
/// unavailable derived scope data.
fn read_chunk_file(worktree: &str, chunk_path: &str) -> std::io::Result<String> {
    use std::io::Read;
    const MAX_CHUNK_BYTES: u64 = 1024 * 1024;
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "chunk path must be a canonical repository-relative path",
        )
    };
    let Some(normalized) = thegn_core::pipeline_chunk::canonical_repo_relative_path(chunk_path)
    else {
        return Err(invalid());
    };
    if normalized.contains('*') {
        return Err(invalid());
    }
    let root = std::fs::canonicalize(worktree)?;
    let candidate = root.join(&normalized);
    let resolved = std::fs::canonicalize(&candidate)?;
    if !resolved.starts_with(&root) {
        return Err(invalid());
    }
    if std::fs::symlink_metadata(&candidate)?
        .file_type()
        .is_symlink()
    {
        return Err(invalid());
    }
    let file = thegn_core::fsperm::open_regular_file_nofollow(&resolved)?;
    let mut bytes = Vec::new();
    file.take(MAX_CHUNK_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CHUNK_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "chunk file exceeds 1 MiB limit",
        ));
    }
    let line_count = bytes.iter().filter(|byte| **byte == b'\n').count()
        + usize::from(!bytes.is_empty() && bytes.last() != Some(&b'\n'));
    if line_count > 8192 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "chunk file exceeds 8192 line limit",
        ));
    }
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The chunk NAME a `files:`/`overlaps:`/`after:` reference resolves to: the
/// chunk file's basename without extension (`…/code/chunk-2.md` →
/// `chunk-2`). The architect's frontmatter names siblings by this stem.
// Only the test-only `chunk_gate` uses this; gated to match it so non-test
// builds do not trip `dead_code` (THE-212).
#[cfg(test)]
fn chunk_name(chunk_path: &str) -> &str {
    std::path::Path::new(chunk_path)
        .file_stem()
        .map(|s| s.to_str().unwrap_or(""))
        .unwrap_or("")
}

/// Read every relevant sibling before the DB writer is acquired. The prepared
/// value carries these exact parsed facts into the atomic roster decision.
fn prepare_chunk_admission(
    db: &Db,
    worktree: &str,
    issue_id: &str,
    chunk_path: &str,
) -> Result<pipeline_chunk::PreparedChunkAdmission> {
    let body = read_chunk_file(worktree, chunk_path).map_err(|e| {
        anyhow::anyhow!("chunk file {chunk_path} is not readable in {worktree}: {e}")
    })?;
    let scope = pipeline_chunk::parse_frontmatter(&body)
        .map_err(|e| anyhow::anyhow!("chunk file {chunk_path} is not a valid scope ({e})"))?;
    let mut siblings = Vec::new();
    for row in db.admission_rows(issue_id, worktree)? {
        if !thegn_core::pipeline_identity::same_issue(&row.issue_id, issue_id)
            || row.worktree_path != worktree
            || !row.status.is_active()
        {
            continue;
        }
        let Some(path) = row
            .chunk_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            continue;
        };
        let parsed = read_chunk_file(&row.worktree_path, path)
            .map_err(|e| format!("{e}"))
            .and_then(|body| pipeline_chunk::parse_frontmatter(&body).map_err(|e| e.to_string()));
        siblings.push(pipeline_chunk::PreparedSiblingScope {
            row: row.id,
            path: path.to_string(),
            scope: Some(parsed),
        });
    }
    Ok(pipeline_chunk::PreparedChunkAdmission {
        path: chunk_path.to_string(),
        scope,
        siblings,
    })
}

fn lead_proof<'a>(
    lease: Option<&'a str>,
    owner: Option<&'a str>,
    admin: bool,
    why: Option<&'a str>,
    lease_gen: Option<i64>,
) -> LeadProof<'a> {
    if admin {
        LeadProof::Admin {
            why: why.unwrap_or(""),
        }
    } else if let (Some(name), Some(owner)) = (lease, owner) {
        match lease_gen {
            Some(generation) => LeadProof::Fenced {
                name,
                owner,
                generation,
            },
            None => LeadProof::Lease { name, owner },
        }
    } else {
        LeadProof::Unbound
    }
}

/// A staged row's handoff is always
/// `.thegn/pipeline/<provider-and-issue>/<stage>/<row>.md`;
/// a caller-chosen `--artifact` there is refused up front.
pub(crate) fn refuse_stage_artifact_override(
    stage: Option<&str>,
    artifact: Option<&str>,
) -> Result<()> {
    if let (Some(stage), Some(_)) = (stage, artifact) {
        let stage = thegn_core::pipeline_report::display_cell(stage);
        return Err(crate::public_refusal(format!(
            "--artifact is not accepted on a pipeline row (--stage {stage}): its handoff path is assigned; drop --artifact"
        )));
    }
    Ok(())
}

pub(crate) fn scope_refusal_public_message(reason: &str) -> String {
    let chunk = reason
        .strip_prefix("chunk scope gate refused ")
        .and_then(|tail| tail.split_once(':').map(|(path, _)| path.trim()))
        .and_then(safe_repo_relative_name);
    let mut rows = Vec::new();
    for (index, token) in reason.split_whitespace().enumerate() {
        if (token.trim_matches(|c: char| !c.is_ascii_alphanumeric()) == "row"
            || token.trim_matches(|c: char| !c.is_ascii_alphanumeric()) == "rows")
            && let Some(next) = reason.split_whitespace().nth(index + 1)
        {
            for id in next
                .split(|c: char| !c.is_ascii_digit())
                .filter(|part| !part.is_empty())
            {
                if !rows.iter().any(|seen| seen == id) {
                    rows.push(id.to_string());
                }
            }
        }
    }
    let row_summary = if rows.is_empty() {
        "active dispatch ownership".to_string()
    } else {
        format!(
            "active dispatch row{} {}",
            if rows.len() == 1 { "" } else { "s" },
            rows.join(", ")
        )
    };
    match chunk {
        Some(chunk) => format!(
            "chunk scope admission was refused for {chunk}: overlap or prerequisite ownership could not be proven ({row_summary}); resolve the scope conflict or explicitly override it"
        ),
        None => format!(
            "chunk scope admission was refused: overlap or prerequisite ownership could not be proven ({row_summary}); resolve the scope conflict or explicitly override it"
        ),
    }
}

fn safe_repo_relative_name(value: &str) -> Option<String> {
    let path = std::path::Path::new(value);
    if path.is_absolute()
        || path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
        || value.is_empty()
        || value.chars().any(char::is_control)
    {
        return None;
    }
    Some(thegn_core::pipeline_report::display_cell(value))
}

/// The `--force` / `--force-reason` combinations `dispatch put` accepts. Only a
/// chunk put has an admission gate to override, so both flags are refused
/// without `--chunk` rather than silently ignored (THE-3400).
fn check_put_force_flags(has_chunk: bool, force: bool, force_reason: Option<&str>) -> Result<()> {
    if !has_chunk {
        anyhow::ensure!(
            !force,
            "dispatch put --force only applies with --chunk (a put without a chunk has no gate to override); drop --force"
        );
        anyhow::ensure!(
            force_reason.is_none(),
            "dispatch put --force-reason only applies with --chunk --force (a put without a chunk has no gate to override); drop --force-reason"
        );
        return Ok(());
    }
    if force && force_reason.is_none_or(|s| s.trim().is_empty()) {
        anyhow::bail!("dispatch put --chunk --force requires --force-reason <reason>");
    }
    if !force && force_reason.is_some() {
        anyhow::bail!("--force-reason requires --force");
    }
    Ok(())
}

pub(crate) fn dispatch_identity(issue_id: &str, worktree: &str) -> Result<(String, String)> {
    let issue =
        thegn_core::pipeline_identity::canonical_issue_id(issue_id).map_err(anyhow::Error::new)?;
    let canonical = std::fs::canonicalize(worktree).map_err(|error| {
        anyhow::anyhow!(
            "worktree '{}' is not usable on this host ({error}); a pipeline row needs a local git worktree root",
            worktree
        )
    })?;
    let root = thegn_core::repo::worktree_root_for_cwd(&canonical);
    if root.as_deref() != Some(canonical.as_path()) {
        if let Some(root) = root {
            anyhow::bail!(
                "worktree '{}' resolves inside git worktree root {}; a pipeline row needs the root",
                worktree,
                root.display()
            );
        }
        anyhow::bail!(
            "worktree '{}' is not the root of a local git worktree",
            worktree
        );
    }
    let canonical_text = canonical.to_str().ok_or_else(|| {
        anyhow::anyhow!(
            "worktree '{}' resolves to a path that cannot be represented as UTF-8; a pipeline row needs a UTF-8 worktree path",
            worktree
        )
    })?;
    Ok((issue, canonical_text.to_owned()))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn claim_admitted_with_refresh(
    db: &Db,
    new: NewDispatch<'_>,
    limit: u32,
    allow_duplicate: Option<&str>,
    worktree: &str,
    issue_id: &str,
    chunk: Option<&str>,
    allow_scope: Option<&str>,
) -> Result<std::result::Result<i64, thegn_core::db::DispatchAdmissionDecision>> {
    claim_admitted_with_refresh_led(
        db,
        new,
        limit,
        allow_duplicate,
        worktree,
        issue_id,
        chunk,
        allow_scope,
        LeadProof::Unbound,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn claim_admitted_with_refresh_led(
    db: &Db,
    new: NewDispatch<'_>,
    limit: u32,
    allow_duplicate: Option<&str>,
    worktree: &str,
    issue_id: &str,
    chunk: Option<&str>,
    allow_scope: Option<&str>,
    proof: LeadProof<'_>,
) -> Result<std::result::Result<i64, thegn_core::db::DispatchAdmissionDecision>> {
    let mut raced_snapshot = None;
    for _ in 0..3 {
        let prepared = chunk
            .map(|p| prepare_chunk_admission(db, worktree, issue_id, p))
            .transpose()?;
        let result = db.claim_dispatch_admitted_led(
            new,
            limit,
            allow_duplicate,
            prepared.as_ref(),
            allow_scope,
            proof,
        )?;
        match result {
            Err(thegn_core::db::DispatchAdmissionDecision::RetryScopeSnapshot { row, path }) => {
                raced_snapshot = Some((row, path));
            }
            Err(thegn_core::db::DispatchAdmissionDecision::ScopeRefused(_))
                if raced_snapshot.is_some() =>
            {
                // The roster changed between preparation and the locked read;
                // surface this attempt as retryable after refresh. The next
                // invocation will show the stable overlap refusal directly.
                let (row, path) = raced_snapshot.take().expect("guarded above");
                return Ok(Err(
                    thegn_core::db::DispatchAdmissionDecision::RetryScopeSnapshot { row, path },
                ));
            }
            other => return Ok(other),
        }
    }
    let (row, path) = raced_snapshot.unwrap_or((0, chunk.unwrap_or_default().to_string()));
    Ok(Err(
        thegn_core::db::DispatchAdmissionDecision::RetryScopeSnapshot { row, path },
    ))
}

fn claim_chunk_put(
    db: &Db,
    new: NewDispatch<'_>,
    limit: u32,
    allow_scope: Option<&str>,
    proof: LeadProof<'_>,
) -> Result<AgentDispatch> {
    let worktree = new.worktree_path.to_string();
    let issue_id = new.issue_id.to_string();
    let chunk_path = new.chunk_path.map(str::to_string);
    let outcome = claim_admitted_with_refresh_led(
        db,
        new,
        limit,
        None,
        &worktree,
        &issue_id,
        chunk_path.as_deref(),
        allow_scope,
        proof,
    )?;
    match outcome {
        Ok(id) => db
            .get_dispatch(id)?
            .ok_or_else(|| anyhow::anyhow!("dispatch {id} vanished after insert")),
        Err(thegn_core::db::DispatchAdmissionDecision::Claim(d)) => Err(crate::public_refusal(
            format!("dispatch refused: {}", d.reason()),
        )),
        Err(thegn_core::db::DispatchAdmissionDecision::ScopeRefused(s)) => {
            Err(crate::public_refusal(scope_refusal_public_message(&s)))
        }
        Err(thegn_core::db::DispatchAdmissionDecision::RetryScopeSnapshot { row, path }) => {
            Err(anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
                "scope snapshot changed at row {row} ({path}); retry admission"
            ))))
        }
    }
}

/// `dispatch claim` — the atomic slot check plus insert.
///
/// The stage's budget comes from `[[pipeline.stages]]`, so the number enforced
/// is the one the operator configured. An unknown stage is refused rather than
/// silently receiving unlimited capacity.
#[allow(clippy::too_many_arguments)]
fn claim(
    cfg: &Config,
    issue_id: &str,
    worktree_path: &str,
    agent_name: &str,
    stage: &str,
    artifact: Option<&str>,
    parent: Option<i64>,
    chunk: Option<&str>,
    allow_duplicate: Option<&str>,
    allow_scope_overlap: Option<&str>,
    proof: LeadProof<'_>,
    json: bool,
) -> Result<()> {
    let db = Db::open()?;
    let Some(stage_config) = cfg.pipeline.stage(stage) else {
        anyhow::bail!(
            "unknown pipeline stage {stage:?}; configure it under [[pipeline.stages]] before claiming work"
        );
    };
    check_parent_stage_before_admission(&db, &cfg.pipeline.stage_names(), parent, Some(stage))?;
    // A grant the harness cannot take command-scoped refuses the launch, so
    // refuse the CLAIM too (THE-440): a row claimed here is dispatched later,
    // and a supervisor should learn about the policy hold before it occupies a
    // slot, not when the worker fails to start.
    crate::cmd::session::policy_admission(cfg, agent_name, stage)?;
    let limit = stage_config.concurrency;
    let outcome = match claim_admitted_with_refresh_led(
        &db,
        NewDispatch {
            issue_id,
            worktree_path,
            agent_name,
            stage: Some(stage),
            parent_id: parent,
            session_id: None,
            artifact_path: artifact,
            chunk_path: chunk,
        },
        limit,
        allow_duplicate,
        worktree_path,
        issue_id,
        chunk,
        allow_scope_overlap,
        proof,
    ) {
        Ok(outcome) => outcome,
        Err(error)
            if error
                .downcast_ref::<thegn_core::db::LeadLeaseConflict>()
                .is_some() =>
        {
            if json {
                super::emit_json(
                    &serde_json::json!({"granted": false, "reason": error.to_string(), "error": "lead_lease"}),
                )?;
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    match outcome {
        Ok(id) => {
            let row = db.get_dispatch(id)?;
            if json {
                let mut v = serde_json::json!({ "granted": true, "id": id });
                if let Some(r) = &row {
                    v["row"] = serde_json::to_value(r)?;
                }
                if let Some(why) = allow_duplicate {
                    v["allowed_duplicate"] = serde_json::json!(why);
                }
                if let Some(why) = allow_scope_overlap {
                    v["forced_scope_overlap"] = serde_json::json!({"reason": why});
                }
                return super::emit_json(&v);
            }
            if let Some(why) = allow_scope_overlap {
                outln!("dispatch {id} claimed for stage {stage} (scope overlap forced: {why})");
            } else if allow_duplicate.is_some() {
                outln!("dispatch {id} claimed (duplicate explicitly authorized)");
            } else {
                outln!("dispatch {id} claimed for stage {stage}");
            }
            Ok(())
        }
        Err(thegn_core::db::DispatchAdmissionDecision::Claim(decision)) => {
            if json {
                super::emit_json(&serde_json::json!({
                    "granted": false,
                    "reason": decision.reason(),
                }))?;
            }
            // Exit 2 = retryable, matching `verify`/`wait`: the supervisor's
            // correct response is to reconcile and try again, not to abort.
            Err(anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
                "dispatch refused: {}\n(exit 2 — reconcile and retry)",
                decision.reason()
            ))))
        }
        Err(thegn_core::db::DispatchAdmissionDecision::ScopeRefused(reason)) => {
            if json {
                super::emit_json(&serde_json::json!({
                    "granted": false,
                    "reason": scope_refusal_public_message(&reason),
                    "retryable": false,
                }))?;
            }
            Err(crate::public_refusal(scope_refusal_public_message(&reason)))
        }
        Err(thegn_core::db::DispatchAdmissionDecision::RetryScopeSnapshot { row, path }) => {
            if json {
                super::emit_json(
                    &serde_json::json!({"granted":false,"reason":format!("scope snapshot changed at row {row} ({path}); retry admission"),"retryable":true}),
                )?;
            }
            Err(anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
                "scope snapshot changed at row {row} ({path}); retry admission"
            ))))
        }
    }
}

/// `dispatch lease` — monitor ownership.
fn lease(action: &str, owner: Option<&str>, ttl: i64, name: &str, json: bool) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let repository = thegn_core::repo::repository_id(&cwd)?;
    let db = Db::open()?;
    let existing = db.pipeline_issue_spellings()?;
    let issue = thegn_core::pipeline_identity::pipeline_lease_issue_id(name, &existing)?;
    let name = thegn_core::pipeline_identity::canonical_pipeline_lease_name(
        repository,
        thegn_core::pipeline_identity::PipelineLeaseScope::Issue(&issue),
    )?;
    match action {
        "show" => {
            let row = db.pipeline_lease_row(&name)?;
            let now = thegn_core::util::now_ms();
            let outcome = lease_show_outcome(row.as_ref(), now);
            let holder = row.as_ref().map(|(owner, _)| owner);
            let (owner, last_owner) = lease_show_owners(row.as_ref(), now);
            let remaining = row
                .as_ref()
                .filter(|(_, expires_at)| *expires_at > now)
                .map(|(_, expires_at)| expires_at - now);
            if json {
                return super::emit_json(&serde_json::json!({
                    "name": name,
                    "outcome": outcome,
                    "owner": owner,
                    "last_owner": last_owner,
                    "expires_in_ms": remaining,
                }));
            }
            match (outcome, holder, remaining) {
                ("live", Some(owner), Some(ms)) => {
                    outln!(
                        "lease {}: held by {} ({}s left)",
                        pipeline_report::display_cell(&name),
                        pipeline_report::display_cell(owner),
                        ms / 1000
                    )
                }
                ("expired", Some(owner), _) => {
                    outln!(
                        "lease {}: expired (last held by {})",
                        pipeline_report::display_cell(&name),
                        pipeline_report::display_cell(owner)
                    )
                }
                _ => outln!("lease {}: free", pipeline_report::display_cell(&name)),
            }
            Ok(())
        }
        "acquire" | "renew" | "release" => {
            let owner = owner.ok_or_else(|| {
                anyhow::anyhow!("--owner is required for `{action}` (a stable id for this monitor)")
            })?;
            if action == "release" {
                let row = db.release_pipeline_lease_row(&name, owner)?;
                let now = thegn_core::util::now_ms();
                let outcome = lease_release_outcome(owner, row.as_ref(), now);
                let released = outcome == "released";
                if json {
                    return super::emit_json(&serde_json::json!({
                        "released": released,
                        "outcome": outcome,
                        "holder": row.map(|(holder, _)| holder),
                    }));
                }
                outln!(
                    "lease {}: {}",
                    pipeline_report::display_cell(&name),
                    match outcome {
                        "released" => "released",
                        "missing" => "missing",
                        "expired" => "expired",
                        _ => "replaced by another owner",
                    }
                );
                return Ok(());
            }
            if action == "renew" {
                let renewed = db.renew_pipeline_lease(&name, owner, ttl)?;
                let (outcome, holder) =
                    lease_renewal_outcome(owner, renewed, thegn_core::util::now_ms());
                if json {
                    super::emit_json(&serde_json::json!({
                        "renewed": outcome == "renewed",
                        "outcome": outcome,
                        "holder": holder,
                    }))?;
                } else {
                    outln!("lease {}: {outcome}", pipeline_report::display_cell(&name));
                }
                if outcome != "renewed" {
                    anyhow::bail!("lease {name} renewal failed: {outcome}");
                }
                return Ok(());
            }
            match db.acquire_pipeline_lease_fenced(&name, owner, ttl)? {
                Ok(generation) => {
                    if json {
                        return super::emit_json(
                            &serde_json::json!({ "acquired": true, "name": name, "owner": owner, "ttl": ttl, "generation": generation }),
                        );
                    }
                    outln!(
                        "lease {}: held by {} for {ttl}s (generation {generation})",
                        pipeline_report::display_cell(&name),
                        pipeline_report::display_cell(owner)
                    );
                    Ok(())
                }
                Err(holder) => {
                    if json {
                        super::emit_json(
                            &serde_json::json!({ "acquired": false, "holder": holder }),
                        )?;
                    }
                    Err(anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
                        "lease {} is held by {} — another monitor is already driving \
                         this pipeline. Stop it, or wait for its lease to lapse, before starting \
                         a second one.\n(exit 2 — retryable)",
                        pipeline_report::display_cell(&name),
                        pipeline_report::display_cell(&holder)
                    ))))
                }
            }
        }
        other => anyhow::bail!(
            "unknown lease action {other:?} (expected: acquire, renew, release, show)"
        ),
    }
}

fn lease_show_outcome(row: Option<&(String, i64)>, now_ms: i64) -> &'static str {
    match row {
        None => "free",
        Some((_, expires_at)) if *expires_at <= now_ms => "expired",
        Some(_) => "live",
    }
}

fn lease_show_owners(row: Option<&(String, i64)>, now_ms: i64) -> (Option<&str>, Option<&str>) {
    match (lease_show_outcome(row, now_ms), row) {
        ("live", Some((owner, _))) => (Some(owner), None),
        ("expired", Some((owner, _))) => (None, Some(owner)),
        _ => (None, None),
    }
}

fn lease_release_outcome(owner: &str, row: Option<&(String, i64)>, now_ms: i64) -> &'static str {
    match row {
        None => "missing",
        Some((row_owner, _)) if row_owner != owner => "replaced",
        Some((_, expires_at)) if *expires_at <= now_ms => "expired",
        Some(_) => "released",
    }
}

fn lease_renewal_outcome(
    owner: &str,
    result: std::result::Result<i64, Option<(String, i64)>>,
    now_ms: i64,
) -> (&'static str, Option<String>) {
    match result {
        Ok(_) => ("renewed", None),
        Err(None) => ("missing", None),
        Err(Some((holder, _))) if holder != owner => ("replaced", Some(holder)),
        Err(Some((holder, expires_at))) if expires_at <= now_ms => ("expired", Some(holder)),
        Err(Some((holder, _))) => ("replaced", Some(holder)),
    }
}

fn bounded_rows(
    db: &Db,
    statuses: &[AgentDispatchStatus],
    what: &str,
) -> Result<(Vec<AgentDispatch>, bool)> {
    let (mut rows, truncated) =
        db.list_dispatches_with_status(statuses, Db::ROSTER_ACTIVE_LIMIT)?;
    rows.sort_by(|a, b| {
        b.dispatched_at_ms
            .cmp(&a.dispatched_at_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    if truncated {
        thegn_core::msg::warn(&bounded_rows_truncation_warning(what));
    }
    Ok((rows, truncated))
}

fn bounded_rows_truncation_warning(what: &str) -> String {
    format!(
        "{what} only the oldest {} active rows",
        Db::ROSTER_ACTIVE_LIMIT
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HistoryPage {
    limit: usize,
    before: Option<i64>,
}

impl Default for HistoryPage {
    fn default() -> Self {
        Self {
            limit: Db::ROSTER_HISTORY_LIMIT,
            before: None,
        }
    }
}

impl HistoryPage {
    fn from_args(limit: Option<u64>, before: Option<i64>) -> Result<Self> {
        Ok(Self {
            limit: limit
                .map(usize::try_from)
                .transpose()?
                .unwrap_or(Db::ROSTER_HISTORY_LIMIT),
            before,
        })
    }
}

fn list_rows(db: &Db, active: bool, page: HistoryPage) -> Result<(Vec<AgentDispatch>, bool)> {
    if !active {
        return db.dispatch_history_page(page.before, page.limit);
    }
    bounded_rows(db, &ACTIVE_STATUSES, "dispatch list --active shows")
}

/// The stderr hint a truncated history page prints: how many rows it showed
/// and the `--before` cursor (the oldest row id on the page) that continues it.
/// `None` for an empty page, which has no cursor to offer.
fn history_cursor_hint(command: &str, rows: &[AgentDispatch]) -> Option<String> {
    let last = rows.last()?;
    Some(format!(
        "{command} shows the newest {} rows of this page; older rows: `thegn {command} --before {}`",
        rows.len(),
        last.id
    ))
}

fn list_history_cursor_hint(
    active: bool,
    truncated: bool,
    rows: &[AgentDispatch],
) -> Option<String> {
    (!active && truncated)
        .then(|| history_cursor_hint("dispatch list", rows))
        .flatten()
}

fn list(active: bool, page: HistoryPage, json: bool) -> Result<()> {
    let db = Db::open()?;
    let (rows, truncated) = list_rows(&db, active, page)?;
    let overrides = db.dispatch_overrides()?;
    if json {
        // One value per row: stored fields, the admitted ownership snapshot,
        // and a display-time read used only to report source-file drift.
        let mut vals: Vec<serde_json::Value> = Vec::with_capacity(rows.len());
        let now_ms = thegn_core::util::now_ms();
        for d in &rows {
            let mut v = serde_json::to_value(d)?;
            annotate_override(&mut v, overrides.get(&d.id));
            // The derived liveness, so a supervisor need not re-implement the
            // exited-vs-running distinction (and get it wrong, as one did).
            v["liveness"] = serde_json::json!(pipeline_run::row_liveness(d, now_ms).token());
            // The derived verdict, and whether it contradicts the row's status.
            // Derived rather than stored so it can never drift from the report
            // it came from (see `pipeline_report::Verdict`).
            let verdict = pipeline_report::verdict_of(d.report.as_deref());
            v["verdict"] = serde_json::json!(verdict.as_str());
            v["verdict_disagrees"] = serde_json::json!(
                pipeline_report::verdict_disagrees_with_status(d.status, verdict)
            );
            let admitted = match db.dispatch_chunk_scope(d.id) {
                Ok(admitted) => {
                    v["chunk_files_admitted"] = admitted
                        .as_ref()
                        .map_or(serde_json::Value::Null, |files| serde_json::json!(files));
                    admitted
                }
                Err(error) => {
                    v["chunk_files_admitted"] = serde_json::Value::Null;
                    v["chunk_scope_error"] = serde_json::json!(error.to_string());
                    None
                }
            };
            let live_files = d
                .chunk_path
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .and_then(|chunk_path| read_chunk_file(&d.worktree_path, chunk_path).ok())
                .and_then(|body| pipeline_chunk::parse_frontmatter(&body).ok())
                .map(|scope| scope.files);
            if let Some(files) = &live_files {
                v["chunk_files_from_file_at_display_time"] = serde_json::json!(files);
            }
            v["chunk_scope_drift"] = match admitted.as_ref() {
                Some(files) => serde_json::json!(live_files.as_ref() != Some(files)),
                None if d.chunk_path.is_some() => serde_json::Value::Null,
                None => serde_json::json!(false),
            };
            vals.push(v);
        }
        super::emit_json(&vals)?;
        if let Some(hint) = list_history_cursor_hint(active, truncated, &rows) {
            thegn_core::msg::warn(&hint);
        }
        return Ok(());
    }
    if rows.is_empty() {
        outln!("no dispatches");
        return Ok(());
    }
    let now_ms = thegn_core::util::now_ms();
    // How many active rows have an exited worker: the number that turns "121
    // running" from a workload into a backlog. Printed once, after the table.
    let mut stale = 0usize;
    // Rows whose recorded outcome contradicts their own report. Counted for the
    // same reason as `stale`: it is invisible from `status`, and it was three
    // rows in the last run — each one a PASS sitting at `failed`.
    let mut disagree = 0usize;
    for d in &rows {
        // A row whose worker exited but which nobody closed prints its status
        // with the exit made explicit — `running!exited` rather than a bare
        // `running` that reads identically to a live worker. Parked rows keep
        // their ordinary status: they are active for redispatch protection,
        // but no longer represent a live worker or a stale exit.
        let status_cell = match pipeline_run::row_liveness(d, now_ms) {
            pipeline_run::RowLiveness::ExitedUnverified { .. } => {
                stale += 1;
                format!("{}!exited", d.status.as_str())
            }
            pipeline_run::RowLiveness::Live
            | pipeline_run::RowLiveness::Parked
            | pipeline_run::RowLiveness::Closed => d.status.as_str().to_string(),
        };
        let status_cell = status_with_override(status_cell, overrides.get(&d.id));
        // What the worker CONCLUDED, which is a different axis from what
        // happened to its row. `!` marks the pair that contradict each other.
        let verdict = pipeline_report::verdict_of(d.report.as_deref());
        let verdict_cell = if pipeline_report::verdict_disagrees_with_status(d.status, verdict) {
            disagree += 1;
            format!("{verdict}!")
        } else if verdict == pipeline_report::Verdict::None {
            "-".to_string()
        } else {
            verdict.to_string()
        };
        let (issue_cell, stage_cell, note) = display_dispatch_cells(
            &d.issue_id,
            d.stage.as_deref().unwrap_or("-"),
            d.note.as_deref(),
        );
        let note = note_with_override(&note, overrides.get(&d.id));
        // The pipeline columns print as `-` when absent rather than collapsing
        // the row's shape, so the table stays column-aligned for a roster that
        // mixes pipeline and plain dispatches.
        outln!(
            "{}  {}  {}  {}  {}  {}  {}  {}  {}  {}",
            d.id,
            status_cell,
            verdict_cell,
            stage_cell,
            d.parent_id
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".into()),
            issue_cell,
            pipeline_report::display_cell(&d.agent_name),
            pipeline_report::display_cell(&d.worktree_path),
            note,
            chunk_cell(d.chunk_path.as_deref()),
        );
    }
    if stale > 0 {
        outln!(
            "\n{stale} row(s) marked `!exited`: the worker is gone but the row is still open. \
             These occupy a slot and are NOT free capacity — run `thegn dispatch verify <id>` \
             and close each with `set-status done|failed` before dispatching more."
        );
    }
    if disagree > 0 {
        outln!(
            "\n{disagree} row(s) whose verdict is marked `!`: the row's status contradicts its \
             own report — a PASS parked at `failed`, or a `done` carrying a FAIL. Usually \
             bookkeeping lost the row rather than the work being bad; read the report with \
             `thegn dispatch status <id>` before re-running anything."
        );
    }
    if let Some(hint) = list_history_cursor_hint(active, truncated, &rows) {
        thegn_core::msg::warn(&hint);
    }
    Ok(())
}

/// The trailing `chunk` column: the basename of the chunk file the row
/// dispatches under — the pointer, not the scope (the scope lives in the
/// file's `files:` frontmatter; `dispatch list --json` carries the parsed
/// list). `-` when unset (every pre-v60 row and any dispatch made without
/// `--chunk`).
fn chunk_cell(chunk_path: Option<&str>) -> String {
    chunk_path
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .and_then(|c| {
            std::path::Path::new(c)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .map(|name| pipeline_report::display_cell(&name))
        .unwrap_or_else(|| "-".into())
}

fn annotate_override(
    value: &mut serde_json::Value,
    override_record: Option<&thegn_core::db::DispatchOverride>,
) {
    if let Some(record) = override_record {
        value["forced"] = serde_json::json!(true);
        value["force_reason"] = serde_json::json!(record.reason);
        value["forced_at_ms"] = serde_json::json!(record.at_ms);
    }
}

fn status_with_override(
    mut status: String,
    override_record: Option<&thegn_core::db::DispatchOverride>,
) -> String {
    if override_record.is_some() {
        status.push_str("(forced)");
    }
    status
}

fn note_with_override(
    note: &str,
    override_record: Option<&thegn_core::db::DispatchOverride>,
) -> String {
    if let Some(record) = override_record {
        format!(
            "{note} (forced: {})",
            pipeline_report::display_cell(&record.reason)
        )
    } else {
        note.to_string()
    }
}

/// The trailing `note` column: the daemon's transport-retry ledger (THE-86),
/// collapsed to one line and truncated so the roster stays scannable. `-`
/// when absent (every pre-v59 row and anything the observer never touched).
fn note_cell(note: Option<&str>) -> String {
    const MAX: usize = 33;
    let Some(n) = note else {
        return "-".into();
    };
    let one_line = n.split_whitespace().collect::<Vec<_>>().join(" ");
    pipeline_report::display_fit(&one_line, MAX)
        .trim_end()
        .to_string()
}

fn display_dispatch_cells(
    issue_id: &str,
    stage: &str,
    note: Option<&str>,
) -> (String, String, String) {
    (
        pipeline_report::display_cell(issue_id),
        pipeline_report::display_cell(stage),
        note_cell(note),
    )
}

/// Render legacy multiline text one terminal-safe physical line at a time.
fn display_multiline(text: &str) -> String {
    text.lines()
        .map(pipeline_report::display_cell)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Should recording `status` prompt for a reason that was not given?
///
/// Pure so the policy is testable without a DB. True only for an outcome that
/// closes a row as *bad* while the row carries nothing explaining why — no
/// `--why`, no report, no prior note. That combination is the one that made 40
/// of the last run's 45 failed/abandoned rows unreadable after the fact.
///
/// This drives a WARNING, never a refusal: a supervisor must always be able to
/// record a bad outcome, and a gate here would mean the worst outcomes are the
/// hardest to write down.
fn wants_a_reason(
    status: AgentDispatchStatus,
    why_given: bool,
    has_report: bool,
    has_note: bool,
) -> bool {
    matches!(
        status,
        AgentDispatchStatus::Failed | AgentDispatchStatus::Abandoned
    ) && !why_given
        && !has_report
        && !has_note
}

fn set_status(
    id: i64,
    status: &str,
    force: bool,
    why: Option<&str>,
    proof: LeadProof<'_>,
    json: bool,
) -> Result<()> {
    // Reject an unparseable status up front — writing `Unknown` back would
    // corrupt the roster the fix exists to protect. `Unknown` is a read-only
    // coercion, never a target a caller may set.
    let parsed = AgentDispatchStatus::parse(status);
    if parsed == AgentDispatchStatus::Unknown {
        anyhow::bail!(
            "unknown dispatch status {status:?} (expected one of: queued, spawning, running, \
             waiting_human, pr_open, merged, landed, superseded, abandoned, keep, done, failed)"
        );
    }
    let db = Db::open()?;
    let result = if db.get_dispatch(id)?.is_none() {
        Err(anyhow::Error::new(thegn_core::db::MissingDispatch { id }))
    } else {
        set_status_on_led(&db, id, parsed, force, why, proof, json)
    };
    if json
        && let Err(error) = &result
        && let Some(kind) = set_status_error_kind(error)
    {
        let message = error
            .downcast_ref::<DoneGateRefused>()
            .map(done_refusal_public_message)
            .unwrap_or_else(|| error.to_string());
        super::emit_json(&serde_json::json!({
            "error": kind,
            "id": id,
            "message": message,
        }))?;
    }
    result.map_err(|error| {
        if let Some(refusal) = error.downcast_ref::<DoneGateRefused>() {
            crate::public_refusal(done_refusal_public_message(refusal))
        } else if error
            .downcast_ref::<thegn_core::db::DispatchTransitionConflict>()
            .is_some()
            || error
                .downcast_ref::<thegn_core::db::MissingDispatch>()
                .is_some()
        {
            crate::public_refusal(error.to_string())
        } else {
            error
        }
    })
}

fn done_refusal_public_message(refusal: &DoneGateRefused) -> String {
    use pipeline_run::VerifyRefusal as V;
    let summary = if refusal.evidence.contains(&V::UnpublishedReservation) {
        "the spawning reservation has not published its session and artifact path yet; wait for publication"
    } else if refusal.evidence.contains(&V::TrustedGateUnproven) {
        "a trusted dispatch gate attestation is required"
    } else if refusal.evidence.contains(&V::Uncommitted) {
        "the artifact is not committed and clean in HEAD; commit it"
    } else if refusal.evidence.contains(&V::Absent) {
        "the artifact does not exist under the worktree"
    } else if refusal.evidence.contains(&V::ReportMissing)
        || refusal.evidence.contains(&V::VerdictNotPass)
        || refusal.evidence.contains(&V::ReportStale)
    {
        "the handoff report is missing, invalid, or stale"
    } else {
        "the required completion evidence is missing"
    };
    format!(
        "dispatch {} is not verifiably finished: {summary}; run `thegn dispatch verify {}` for detail, or use `--force` with `--why` to record an override",
        refusal.id, refusal.id
    )
}

fn set_status_error_kind(err: &anyhow::Error) -> Option<&'static str> {
    if let Some(conflict) = err.downcast_ref::<thegn_core::db::DispatchTransitionConflict>() {
        return Some(match conflict {
            thegn_core::db::DispatchTransitionConflict::Illegal { .. } => "illegal_transition",
            thegn_core::db::DispatchTransitionConflict::Stale { .. } => "stale",
        });
    }
    if err
        .downcast_ref::<thegn_core::db::LeadLeaseConflict>()
        .is_some()
    {
        return Some("lead_lease");
    }
    if err.downcast_ref::<DoneGateRefused>().is_some() {
        return Some("missing_evidence");
    }
    if err
        .downcast_ref::<thegn_core::db::MissingDispatch>()
        .is_some()
    {
        return Some("missing_row");
    }
    if err
        .downcast_ref::<thegn_core::db::DoneEvidenceChanged>()
        .is_some()
    {
        return Some("stale");
    }
    None
}

/// Write a non-forced status transition. With a [`thegn_core::db::DoneFence`]
/// (captured before the done gate ran) the write re-checks the gate's evidence
/// inside its transaction and refuses a row that changed since. `transition`
/// is `(expected, to)`; a fence only ever applies to `to == Done`.
pub(crate) fn write_status(
    db: &Db,
    id: i64,
    transition: (AgentDispatchStatus, AgentDispatchStatus),
    fence: Option<&thegn_core::db::DoneFence>,
    note: Option<&str>,
    proof: LeadProof<'_>,
) -> Result<()> {
    match fence {
        Some(fence) => db.set_dispatch_done_fenced(id, transition.0, fence, note, proof),
        None => db.set_dispatch_status_led(id, transition.0, transition.1, note, proof),
    }
}

fn set_status_on_led(
    db: &Db,
    id: i64,
    parsed: AgentDispatchStatus,
    force: bool,
    why: Option<&str>,
    proof: LeadProof<'_>,
    json: bool,
) -> Result<()> {
    // Snapshot the gate's evidence BEFORE reading the row or running the gate,
    // so any change after this point is caught inside the write transaction.
    // A missing row refuses here: a non-forced done never reaches
    // `write_status` without a fence.
    let fence = if parsed == AgentDispatchStatus::Done && !force {
        Some(
            db.done_fence(id)?
                .ok_or_else(|| anyhow::Error::new(thegn_core::db::MissingDispatch { id }))?,
        )
    } else {
        None
    };
    let row = db
        .get_dispatch(id)?
        .ok_or_else(|| anyhow::anyhow!("no dispatch with id {id}"))?;
    if force && parsed != AgentDispatchStatus::Done {
        anyhow::bail!("`--force` only overrides the `done` gate");
    }
    if force && why.is_none_or(|reason| reason.trim().is_empty()) {
        anyhow::bail!("set-status done --force requires --why '<reason>' (recorded on the row)");
    }
    if !thegn_core::db::set_status_transition_allowed(row.status, parsed) {
        return Err(anyhow::Error::new(
            thegn_core::db::DispatchTransitionConflict::Illegal {
                id,
                from: row.status,
                to: parsed,
            },
        ));
    }
    db.check_dispatch_lead(id, proof)?;
    // Only `done` has artifact evidence requirements, and `--force` overrides
    // that gate. The mutation repeats the lease check atomically with its write.
    if parsed == AgentDispatchStatus::Done && !force {
        done_gate_bound(db, &row)?;
    }
    // A supplied reason is primary audit data, not cache context: commit it
    // atomically with the status so the command cannot claim success after
    // silently losing the explanation.
    let force_reason = if force {
        let reason = why.ok_or_else(|| {
            anyhow::anyhow!(
                "set-status done --force requires --why '<reason>' (recorded on the row)"
            )
        })?;
        db.set_dispatch_status_forced_led(
            id,
            row.status,
            AgentDispatchStatus::Done,
            reason,
            proof,
        )?;
        Some(
            db.dispatch_override(id)?
                .ok_or_else(|| anyhow::anyhow!("forced completion has no stored override"))?
                .reason,
        )
    } else if let Some(w) = why.map(str::trim).filter(|w| !w.is_empty()) {
        write_status(
            db,
            id,
            (row.status, parsed),
            fence.as_ref(),
            Some(&format!("set-status {}: {w}", parsed.as_str())),
            proof,
        )?;
        None
    } else {
        write_status(db, id, (row.status, parsed), fence.as_ref(), None, proof)?;
        None
    };
    let unexplained = wants_a_reason(
        parsed,
        why.is_some_and(|w| !w.trim().is_empty()),
        row.report.as_deref().is_some_and(|r| !r.trim().is_empty()),
        row.note.as_deref().is_some_and(|n| !n.trim().is_empty()),
    );
    if json {
        let mut v = serde_json::json!({ "id": id, "status": parsed.as_str() });
        if force {
            // A forced completion is never invisible.
            v["forced"] = serde_json::json!(true);
            v["force_reason"] = serde_json::json!(force_reason.as_deref().unwrap_or(""));
        }
        if unexplained {
            v["unexplained"] = serde_json::json!(true);
        }
        return super::emit_json(&v);
    }
    if force {
        outln!(
            "dispatch {id} → {} (forced: {})",
            parsed.as_str(),
            pipeline_report::display_cell(force_reason.as_deref().unwrap_or(""))
        );
    } else {
        outln!("dispatch {id} → {}", parsed.as_str());
    }
    if unexplained {
        outln!(
            "note: row {id} is now {} with nothing recording why — no --why, no report, no \
             note. That is how 40 of the last run's 45 bad rows became unreadable. Pass \
             `--why '<reason>'` next time, or add one now with `thegn dispatch note {id} \
             --text '<reason>'`.",
            parsed.as_str()
        );
    }
    Ok(())
}

/// The `set-status done` gate (THE-76 + THE-88): a row that carries an
/// artifact may only be recorded done when its handoff is real. The gates live
/// in [`pipeline_run::verify_report`]:
///
/// 1. The artifact is present in the row's worktree, committed in `HEAD`, and
///    unchanged at that path
///    (THE-76's original rule — a session exiting is not a handoff).
/// 2. The row carries a non-empty report with an explicit PASS and successful
///    gate citation. When the report has a recorded HEAD, that commit must
///    still contain the unchanged artifact.
/// 3. An artifact-bearing row has a trusted gate attestation for its current
///    committed HEAD and clean worktree.
///
/// `--force` is the deliberate override for all three checks (the refusal names
/// it). Pane-exit auto-stamps (`pty_drain.rs:855-895`) bypass the gate
/// entirely — that path writes the typed status for attribution, not as a
/// handoff verdict, so it is not subject to these checks.
#[cfg(test)]
fn done_gate(row: &AgentDispatch) -> Result<()> {
    let report = pipeline_run::verify_report(&verify_facts(row));
    require_done_report(row.id, report)
}

pub(crate) fn done_gate_bound(db: &Db, row: &AgentDispatch) -> Result<()> {
    if row.status == AgentDispatchStatus::Spawning
        && row
            .session_id
            .as_deref()
            .is_none_or(|session| session.trim().is_empty())
    {
        return Err(DoneGateRefused {
            id: row.id,
            reasons: vec![
                "unpublished reservation: the row is still spawning and no session is published for it; wait for the session to publish (or open one), or record it with `--force --why '<reason>'`".into(),
            ],
            evidence: vec![pipeline_run::VerifyRefusal::UnpublishedReservation],
        }
        .into());
    }
    let kind = db.dispatch_kind(row.id)?;
    if let Some(reason) = pipeline_run::typed_kind_refusal(
        kind.as_deref(),
        row.stage.as_deref(),
        row.artifact_path.as_deref(),
    ) {
        return Err(DoneGateRefused {
            id: row.id,
            reasons: vec![reason],
            evidence: vec![pipeline_run::VerifyRefusal::WrongIdentity],
        }
        .into());
    }
    let report_head = db.dispatch_report_head(row.id)?;
    let facts = verify_facts_with_report_head(row, report_head.as_deref());
    require_done_report(row.id, pipeline_run::verify_report(&facts))?;
    if row
        .artifact_path
        .as_deref()
        .is_some_and(|path| !path.trim().is_empty())
    {
        let latest = db.latest_gate_attestation(row.id)?;
        let trusted = gate::trusted_gate_for(row, latest.as_ref());
        if !trusted.is_satisfied() {
            return Err(DoneGateRefused {
                id: row.id,
                reasons: vec![trusted.detail(row.id)],
                evidence: vec![pipeline_run::VerifyRefusal::TrustedGateUnproven],
            }
            .into());
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct DoneGateRefused {
    pub(crate) id: i64,
    pub(crate) reasons: Vec<String>,
    pub(crate) evidence: Vec<pipeline_run::VerifyRefusal>,
}

impl std::fmt::Display for DoneGateRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "dispatch {} is not verifiably finished:\n  - {}\nrun `thegn dispatch verify {}` for detail, or `--force` to record it anyway",
            self.id,
            self.reasons.join("\n  - "),
            self.id
        )
    }
}

impl std::error::Error for DoneGateRefused {}

fn require_done_report(id: i64, report: pipeline_run::VerifyReport) -> Result<()> {
    if report.ok {
        return Ok(());
    }
    Err(anyhow::Error::new(DoneGateRefused {
        id,
        reasons: report.reasons,
        evidence: report.refusals,
    }))
}

/// Gather the filesystem/git facts for one roster row — the single
/// implementation shared by `dispatch verify`, the `done` gate, and
/// `session open --resume-work`'s finisher facts. A row with
/// no artifact is never sent to git; stage-less rows retain plain-dispatch
/// behavior while pipeline rows are refused by `verify_report`.
/// `pub(crate)`: the resume path in `cmd/session.rs` reads the same facts —
/// one implementation, two callers.
pub(crate) fn verify_facts(row: &AgentDispatch) -> pipeline_run::VerifyFacts {
    verify_facts_with_report_head(row, None)
}

fn verify_facts_with_report_head(
    row: &AgentDispatch,
    report_head: Option<&str>,
) -> pipeline_run::VerifyFacts {
    verify_facts_observed(row, report_head, &mut || {})
}

/// Collects the verification facts one at a time and refuses a mixed
/// snapshot (THE-1945): HEAD is observed before and after the collection and
/// the artifact bytes and `git status --porcelain` are re-read at the end; an
/// unreadable HEAD on either side counts as moved. Any difference forces the
/// worktree state to `Unknown`, which `verify_report` turns into the typed
/// `WorktreeUnknown` refusal. `between` runs after every git read (the
/// report-binding block included) and before the closing observation (a test
/// seam for mid-verification races).
///
/// Cost: two extra bounded `git rev-parse` calls, one extra bounded
/// `git status --porcelain` and one extra bounded file read per verification,
/// on the same blocking paths as the existing git reads.
fn verify_facts_observed(
    row: &AgentDispatch,
    report_head: Option<&str>,
    between: &mut dyn FnMut(),
) -> pipeline_run::VerifyFacts {
    // THE-88: report presence is a row fact even for plain dispatches. It is
    // only a completion gate when an artifact is present, but `dispatch
    // verify` should faithfully report the column in either case.
    let report_present = row.report.as_deref().is_some_and(|r| !r.trim().is_empty());
    let report_verdict = pipeline_report::verdict_of(row.report.as_deref());
    let Some(artifact) = row
        .artifact_path
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_string)
    else {
        return pipeline_run::VerifyFacts {
            stage: row.stage.clone(),
            artifact: None,
            artifact_identity: pipeline_run::ArtifactIdentity::NotPipeline,
            artifact_empty: false,
            artifact_content: pipeline_run::ArtifactContent::NotRead,
            exists: false,
            tracked: false,
            artifact_probe_unknown: false,
            artifact_snapshot_moved: false,
            dirty: false,
            worktree_state: None,
            // A plain (non-pipeline) row is never gated; the report fact is
            // still returned so verify reflects the row faithfully.
            report_present,
            report_verdict,
            report_gate_valid: true,
            report_commit_binding: pipeline_run::ReportCommitBinding::Unbound,
        };
    };
    #[cfg(test)]
    VERIFY_GIT_PASSES.with(|passes| passes.set(passes.get() + 1));
    let wt = std::path::Path::new(&row.worktree_path);
    let head_before = observe_head(wt);
    // `symlink_metadata`, not `is_file`/`exists`: the final component must be
    // a regular file, not a symlink to one. A committed symlink at the artifact
    // path is `tracked` (the link itself is in the index) but redirects the
    // Lead's artifact read at whatever the worker pointed it at — the gate
    // must not bless that as a handoff. (It reads as `exists=false`, the same
    // refusal as a missing file; `--force` remains the deliberate override.
    // A symlink on an *intermediate* component is refused directly by
    // `artifact_chain_is_plain`; `tracked` is the second line of defence:
    // `git ls-files` matches index paths, and paths under a linked directory
    // are not in the index.)
    let chain_ok = artifact_chain_is_plain(wt, &artifact);
    let exists = chain_ok
        && wt
            .join(&artifact)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file());
    let artifact_empty = chain_ok
        && wt
            .join(&artifact)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == 0);
    let (artifact_content, bytes_before) = if row.stage.is_some() && exists {
        read_artifact_snapshot(&wt.join(&artifact))
    } else {
        (pipeline_run::ArtifactContent::NotRead, None)
    };
    let artifact_identity = match row.stage.as_deref() {
        None => pipeline_run::ArtifactIdentity::NotPipeline,
        Some(stage) => {
            let expected = pipeline_run::artifact_path(&row.issue_id, stage, row.id);
            if pipeline_run::artifact_path_matches(&row.issue_id, stage, row.id, &artifact) {
                pipeline_run::ArtifactIdentity::Canonical
            } else {
                pipeline_run::ArtifactIdentity::Mismatch { expected }
            }
        }
    };
    let tracked_in_index = git_exit_0_or_1(
        wt,
        &["ls-files", "--error-unmatch", "--", artifact.as_str()],
    );
    let git_root = match thegn_core::util::git_out_path(wt, &["rev-parse", "--show-toplevel"]) {
        Ok(root) => root.canonicalize().ok(),
        Err(error) => {
            note_git_read_failure("rev-parse --show-toplevel", wt, &error);
            None
        }
    };
    let worktree_binding_valid = git_root
        .zip(wt.canonicalize().ok())
        .is_some_and(|(git_root, row_root)| git_root == row_root);
    // The artifact must be present in HEAD and byte-for-byte clean relative to
    // it. `ls-files` alone blesses a newly staged file, which is not a durable
    // handoff and disappears if the worktree is cleaned.
    let artifact_diff_clean = if worktree_binding_valid && tracked_in_index == Some(true) {
        git_exit_0_or_1(wt, &["diff", "--quiet", "HEAD", "--", artifact.as_str()])
    } else {
        None
    };
    let artifact_probe_unknown = !worktree_binding_valid
        || tracked_in_index.is_none()
        || (tracked_in_index == Some(true) && artifact_diff_clean.is_none());
    let tracked = worktree_binding_valid
        && tracked_in_index == Some(true)
        && artifact_diff_clean == Some(true);
    let status = match git_text_local(wt, &["status", "--porcelain"]) {
        Ok(status) => Some(status),
        Err(error) => {
            note_git_read_failure("status --porcelain", wt, &error);
            None
        }
    };
    let worktree_state = worktree_state_from_status(status.as_deref());
    let dirty = worktree_state == pipeline_run::WorktreeState::Dirty;
    // THE-88: a row carrying an artifact must also file a report —
    // `verify_report` turns the missing case into an `ok=false` reason that
    // names the `dispatch report` command as the fix.
    let mut facts = pipeline_run::VerifyFacts {
        stage: row.stage.clone(),
        artifact: Some(artifact),
        artifact_identity,
        artifact_empty,
        artifact_content,
        exists,
        tracked,
        artifact_probe_unknown,
        artifact_snapshot_moved: false,
        dirty,
        worktree_state: Some(worktree_state),
        report_present,
        report_verdict,
        report_gate_valid: report_verdict != pipeline_report::Verdict::Pass
            || row
                .report
                .as_deref()
                .is_none_or(|report| pipeline_report::gate_evidence(report).is_some()),
        report_commit_binding: pipeline_run::ReportCommitBinding::Unbound,
    };
    if report_present && let Some(report_head) = report_head {
        if !is_hex_oid(report_head) {
            facts.report_commit_binding =
                pipeline_run::report_commit_binding(Some(report_head), None, None, None);
        } else {
            let head = match git_text_local(wt, &["rev-parse", "--verify", "HEAD"]) {
                Ok(head) if !head.is_empty() => Some(head),
                Ok(_) => None,
                Err(error) => {
                    note_git_read_failure("rev-parse --verify HEAD", wt, &error);
                    None
                }
            };
            let (is_ancestor, artifact_unchanged) =
                match (head.as_deref(), facts.artifact.as_deref()) {
                    (Some(head), Some(artifact)) => (
                        git_exit_0_or_1(wt, &["merge-base", "--is-ancestor", report_head, head]),
                        git_exit_0_or_1(
                            wt,
                            &["diff", "--quiet", report_head, head, "--", artifact],
                        ),
                    ),
                    _ => (None, None),
                };
            facts.report_commit_binding = pipeline_run::report_commit_binding(
                Some(report_head),
                head.as_deref(),
                is_ancestor,
                artifact_unchanged,
            );
        }
    }
    // Closing observation: after every git read above, including the
    // report-binding block, so `tracked`/`worktree_state`/the binding all
    // describe one snapshot.
    between();
    let head_after = observe_head(wt);
    let bytes_after = if row.stage.is_some() && exists {
        facts
            .artifact
            .as_deref()
            .and_then(|a| read_artifact_snapshot(&wt.join(a)).1)
    } else {
        None
    };
    let status_after = match git_text_local(wt, &["status", "--porcelain"]) {
        Ok(s) => Some(s),
        Err(error) => {
            note_git_read_failure("status --porcelain", wt, &error);
            None
        }
    };
    let snapshot_moved = head_before.is_none()
        || head_after.is_none()
        || head_before != head_after
        || bytes_before != bytes_after
        || status != status_after;
    if snapshot_moved {
        tracing::warn!(
            target: "thegn::dispatch",
            worktree = %wt.display(),
            "verification snapshot moved or was unobservable (HEAD, artifact bytes or status changed while facts were collected)"
        );
        facts.worktree_state = Some(pipeline_run::WorktreeState::Unknown);
        facts.dirty = false;
        facts.artifact_snapshot_moved = true;
    }
    facts
}

// How many times this thread ran the Git-backed half of
// `verify_facts_observed`: a test seam for callers that must not shell out.
#[cfg(test)]
thread_local! {
    static VERIFY_GIT_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Live-session membership probes a reap plan made: a test seam that
    // catches per-row scans of the roster.
    static REAP_SESSION_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether `session` is in the plan's shared live-session set.
fn reap_session_is_live(live: &std::collections::HashSet<&str>, session: &str) -> bool {
    #[cfg(test)]
    REAP_SESSION_PROBES.with(|probes| probes.set(probes.get() + 1));
    live.contains(session)
}

fn observe_head(wt: &std::path::Path) -> Option<String> {
    match git_text_local(wt, &["rev-parse", "--verify", "HEAD"]) {
        Ok(head) if !head.is_empty() => Some(head),
        Ok(_) => None,
        Err(error) => {
            note_git_read_failure("rev-parse --verify HEAD", wt, &error);
            None
        }
    }
}

/// Classifies the artifact and returns the bounded bytes (at most
/// `ARTIFACT_MAX_BYTES + 1`) that classification was made from, so callers can
/// compare what was read, not just its class (THE-1945).
fn read_artifact_snapshot(
    path: &std::path::Path,
) -> (pipeline_run::ArtifactContent, Option<Vec<u8>>) {
    use std::io::Read;

    let Ok(file) = thegn_core::fsperm::open_regular_file_nofollow(path) else {
        return (pipeline_run::ArtifactContent::Unreadable, None);
    };
    let mut bytes = Vec::new();
    if file
        .take(pipeline_run::ARTIFACT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return (pipeline_run::ArtifactContent::Unreadable, None);
    }
    let over_limit = bytes.len() as u64 > pipeline_run::ARTIFACT_MAX_BYTES;
    (
        pipeline_run::classify_artifact_bytes(&bytes, over_limit),
        Some(bytes),
    )
}

/// True when every directory component between the worktree and the artifact's
/// final component is a real directory (no symlink) and the artifact path is
/// relative without `..`; the final component is judged separately by the
/// callers.
fn artifact_chain_is_plain(wt: &std::path::Path, artifact: &str) -> bool {
    use std::path::Component;

    let components: Vec<Component<'_>> = std::path::Path::new(artifact).components().collect();
    if components.is_empty()
        || components
            .iter()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return false;
    }
    let mut cur = wt.to_path_buf();
    for component in &components[..components.len() - 1] {
        cur.push(component.as_os_str());
        // A symlink reports `is_symlink`, not `is_dir`, so this refuses links
        // and missing directories alike.
        if !cur.symlink_metadata().is_ok_and(|m| m.file_type().is_dir()) {
            return false;
        }
    }
    true
}

/// Return Some(true/false) for Git exit 0/1, bounded by GITLOC_READ_DEADLINE;
/// other failures are unknown.
fn git_exit_0_or_1(worktree: &std::path::Path, args: &[&str]) -> Option<bool> {
    let outcome = thegn_core::git_run::git_run(
        worktree,
        args,
        &thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE),
        &NO_CANCEL,
    );
    if outcome.is_success() {
        return Some(true);
    }
    match outcome {
        thegn_core::git_run::GitOutcome::Exit { code: Some(1), .. } => Some(false),
        other => {
            note_git_read_failure(args.first().copied().unwrap_or("git"), worktree, &other);
            None
        }
    }
}

/// The bounded read policy for the dispatch artifact gate (CLI path, off the compositor loop).
static NO_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Run Git in `worktree` under `GitPolicy::read(GITLOC_READ_DEADLINE)`; trimmed UTF-8 text.
/// Empty success is `Ok("")`; every other outcome is a typed error (never `None`).
pub(crate) fn git_text_local(
    worktree: &std::path::Path,
    args: &[&str],
) -> std::result::Result<String, thegn_core::git_run::GitTextError> {
    let mut guarded = vec![
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "submodule.recurse=false",
    ];
    guarded.extend_from_slice(args);
    if let Some(command_index) = args
        .iter()
        .position(|arg| matches!(*arg, "status" | "diff"))
    {
        let command = args[command_index];
        let cached_diff = command == "diff"
            && args
                .iter()
                .skip(command_index + 1)
                .take_while(|arg| **arg != "--")
                .any(|arg| *arg == "--cached");
        let policy = if command == "status" {
            Some("--ignore-submodules=dirty")
        } else if cached_diff {
            None
        } else {
            Some("--ignore-submodules=all")
        };
        if let Some(policy) = policy {
            let end = guarded
                .iter()
                .position(|arg| *arg == "--")
                .unwrap_or(guarded.len());
            guarded.insert(end, policy);
        }
    }
    thegn_core::git_run::git_run(
        worktree,
        &guarded,
        &thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE),
        &NO_CANCEL,
    )
    .into_text()
    .map(|text| text.trim().to_string())
}

/// Log why a verify-time Git read could not be trusted; the fact then keeps
/// its fail-closed value.
fn note_git_read_failure(what: &str, worktree: &std::path::Path, error: &dyn std::fmt::Display) {
    tracing::warn!(target: "thegn::pipeline", read = what, worktree = %worktree.display(), error = %error,
        "dispatch verify could not read Git; treating the fact as unverified");
}

fn is_hex_oid(value: &str) -> bool {
    (40..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn worktree_state_from_status(status: Option<&str>) -> pipeline_run::WorktreeState {
    match status {
        Some("") => pipeline_run::WorktreeState::Clean,
        Some(_) => pipeline_run::WorktreeState::Dirty,
        None => pipeline_run::WorktreeState::Unknown,
    }
}

/// A reap plan: the reaps, each row's run reference, and its evidence.
pub(crate) type ReapPlan = (
    Vec<pipeline_reap::Reap>,
    HashMap<i64, thegn_core::issue::DispatchRunRef>,
    HashMap<i64, ReapRowEvidence>,
);

/// A waiting-human row created by the daemon reaper can be reconciled once
/// the recorded worker session is confirmed absent. Other parked rows may be
/// waiting on a human decision and must remain untouched.
fn is_daemon_parked_row(row: &AgentDispatch) -> bool {
    row.status == AgentDispatchStatus::WaitingHuman
        && row
            .note
            .as_deref()
            .is_some_and(|note| note.starts_with("reaped (daemon): "))
}

/// A [`ReapPlan`] plus whether the row limit truncated it.
type LimitedReapPlan = (
    Vec<pipeline_reap::Reap>,
    HashMap<i64, thegn_core::issue::DispatchRunRef>,
    HashMap<i64, ReapRowEvidence>,
    bool,
);

/// `dispatch reap` — reconcile active rows against the daemon and git.
///
/// Plan a reap of every active row against the daemon's live session snapshot
/// and durable exit stamps. Missing both is unknown and cannot trigger a row
/// transition.
///
/// Shared with the daemon's periodic self-heal
/// (`crate::daemon::pipeline_reaper`) so the two can never disagree about what
/// a row's facts are. Only the PLAN is shared: the two callers deliberately
/// apply different policies to it — the CLI records the supervisor's verdict
/// directly, the daemon parks rather than failing (see that module's header).
///
/// Blocking: reads each row's worktree and shells out to `git`, so a caller on
/// an async runtime must run this inside `spawn_blocking`.
pub(crate) fn reap_plan(db: &Db, live_ids: Option<&[String]>) -> Result<ReapPlan> {
    let (plan, run_refs, evidence, truncated) =
        reap_plan_limited(db, live_ids, CLI_REAP_ROW_LIMIT)?;
    if truncated {
        thegn_core::msg::warn(&format!(
            "dispatch reap plan covers only the oldest {CLI_REAP_ROW_LIMIT} active rows; re-run after --apply to continue"
        ));
    }
    Ok((plan, run_refs, evidence))
}

fn reap_plan_limited(
    db: &Db,
    live_ids: Option<&[String]>,
    limit: usize,
) -> Result<LimitedReapPlan> {
    let (snapshots, truncated) = db.reap_dispatch_snapshots_with_status(
        &[
            AgentDispatchStatus::Spawning,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
        ],
        limit,
    )?;
    let snapshots: Vec<_> = snapshots
        .into_iter()
        .filter(|(row, _, _)| {
            matches!(
                row.status,
                AgentDispatchStatus::Spawning | AgentDispatchStatus::Running
            ) || is_daemon_parked_row(row)
        })
        .collect();
    let rows: Vec<_> = snapshots.iter().map(|(row, _, _)| row.clone()).collect();
    // A spawning row's run identity is not settled yet: an exit stamp it
    // carries belongs to an earlier run, so it gets no fence and is never
    // auto-reaped (THE-242).
    let run_refs: HashMap<i64, thegn_core::issue::DispatchRunRef> = snapshots
        .iter()
        .filter(|(row, _, _)| row.status != AgentDispatchStatus::Spawning)
        .map(|(_, run, _)| (run.id, run.clone()))
        .collect();
    let mut evidence = reap_row_evidence(db, &rows);
    drop_foreign_fences(&mut evidence, snapshots.iter().map(|(_, run, _)| run));
    for (row, _, note_id) in &snapshots {
        if let Some(note_id) = note_id {
            evidence.entry(row.id).or_default().park_note_id = Some(*note_id);
        }
    }
    Ok((
        reap_plan_rows(&rows, live_ids, &evidence),
        run_refs,
        evidence,
        truncated,
    ))
}

/// The per-row database evidence the reap plan needs beyond the row snapshot:
/// the latest gate attestation, plus the same row snapshot that `set-status
/// done` checks (THE-3400). Read under the caller's database handle; the
/// filesystem and git work happens later, in `reap_plan_rows`.
#[derive(Debug, Default)]
pub(crate) struct ReapRowEvidence {
    pub(crate) attestation: Option<thegn_core::StoredGateAttestation>,
    pub(crate) done_fence: Option<thegn_core::db::DoneFence>,
    /// Latest dispatch note id for a daemon-owned parked row, captured with
    /// its status and run identity by the candidate query.
    pub(crate) park_note_id: Option<i64>,
    /// The done-gate evidence could not be read. A row whose evidence is
    /// unreadable is never auto-closed.
    pub(crate) unreadable: bool,
}

/// Read `ReapRowEvidence` for every row. Database reads only.
pub(crate) fn reap_row_evidence(db: &Db, rows: &[AgentDispatch]) -> HashMap<i64, ReapRowEvidence> {
    rows.iter()
        .map(|row| {
            let mut evidence = ReapRowEvidence::default();
            match db.latest_gate_attestation(row.id) {
                Ok(attestation) => evidence.attestation = attestation,
                Err(error) => {
                    tracing::debug!(target: "thegn::pipeline", row = row.id, %error, "reap could not read latest gate attestation")
                }
            }
            match db.done_fence(row.id) {
                Ok(fence) => evidence.done_fence = fence,
                Err(error) => {
                    tracing::debug!(
                        target: "thegn::pipeline", row = row.id, %error,
                        "reap could not read done-gate evidence"
                    );
                    evidence.unreadable = true;
                }
            }
            (row.id, evidence)
        })
        .collect()
}

/// The done-gate evidence is read after the row snapshot, so a replacement run
/// published in between would lend its handoff fields to the old run's exit.
/// Drop any fence that does not belong to the run the snapshot observed; that
/// row cannot be auto-closed.
pub(crate) fn drop_foreign_fences<'a>(
    evidence: &mut HashMap<i64, ReapRowEvidence>,
    runs: impl IntoIterator<Item = &'a thegn_core::issue::DispatchRunRef>,
) {
    for run in runs {
        if let Some(row) = evidence.get_mut(&run.id)
            && row.done_fence.as_ref().is_some_and(|fence| fence.run != *run)
        {
            row.done_fence = None;
        }
    }
}

/// Why a row the reap policy would close as `done` must not be auto-closed:
/// the checks `done_gate_bound` applies on top of the facts `pipeline_reap`
/// sees (typed kind, report HEAD binding). `None` keeps the verdict.
fn reap_close_done_override(
    row: &AgentDispatch,
    evidence: Option<&ReapRowEvidence>,
    binding: pipeline_run::ReportCommitBinding,
) -> Option<pipeline_reap::ReapVerdict> {
    if evidence.is_some_and(|e| e.unreadable) {
        return Some(pipeline_reap::ReapVerdict::Unknown {
            why: "worker is gone but the row's dispatch kind or report binding could not be read; retry the reap, or reconcile this row by hand",
        });
    }
    let (kind, stage, artifact) = match evidence.and_then(|e| e.done_fence.as_ref()) {
        Some(fence) => (
            fence.dispatch_kind.as_deref(),
            fence.stage.as_deref(),
            fence.artifact_path.as_deref(),
        ),
        None => (None, row.stage.as_deref(), row.artifact_path.as_deref()),
    };
    if pipeline_run::typed_kind_refusal(kind, stage, artifact).is_some() {
        return Some(pipeline_reap::ReapVerdict::NeedsDecision {
            why: "worker is gone but the row's typed dispatch kind refuses a gated close — run `thegn dispatch verify <row>` and decide by hand",
        });
    }
    match binding {
        pipeline_run::ReportCommitBinding::Stale => {
            Some(pipeline_reap::ReapVerdict::NeedsDecision {
                why: "worker is gone and its report is bound to an older or changed artifact commit — file a fresh report at the current HEAD, or decide by hand",
            })
        }
        pipeline_run::ReportCommitBinding::Unknown => Some(pipeline_reap::ReapVerdict::Unknown {
            why: "worker is gone but the report's commit binding could not be verified; retry the reap, or reconcile this row by hand",
        }),
        pipeline_run::ReportCommitBinding::Unbound | pipeline_run::ReportCommitBinding::Bound => {
            None
        }
    }
}

fn reap_facts(
    f: &pipeline_run::VerifyFacts,
    worker: pipeline_reap::WorkerLiveness,
    trusted_gate_ok: bool,
) -> pipeline_reap::ReapFacts {
    pipeline_reap::ReapFacts {
        worker,
        artifact_exists: f.exists,
        artifact_tracked: f.tracked,
        artifact_probe_unknown: f.artifact_probe_unknown,
        artifact_snapshot_moved: f.artifact_snapshot_moved,
        report_present: f.report_present,
        report_verdict: f.report_verdict,
        report_gate_valid: f.report_gate_valid,
        worktree_unknown: f.worktree_state == Some(pipeline_run::WorktreeState::Unknown),
        trusted_gate_ok,
        artifact_ok: f.stage.is_none()
            || (matches!(
                &f.artifact_identity,
                pipeline_run::ArtifactIdentity::Canonical
            ) && !f.artifact_empty
                && f.artifact_content == pipeline_run::ArtifactContent::Valid),
    }
}

/// The facts for a row whose verdict never reads the artifact or report: every
/// artifact fact is the "nothing observed" value and only `worker` is real.
fn reap_facts_without_artifact(worker: pipeline_reap::WorkerLiveness) -> pipeline_reap::ReapFacts {
    pipeline_reap::ReapFacts {
        worker,
        artifact_exists: false,
        artifact_tracked: false,
        artifact_probe_unknown: false,
        artifact_snapshot_moved: false,
        artifact_ok: false,
        report_present: false,
        report_verdict: pipeline_report::Verdict::None,
        report_gate_valid: false,
        worktree_unknown: false,
        trusted_gate_ok: false,
    }
}

/// What the daemon's live roster and the row's exit stamp say about its worker.
fn reap_worker_liveness(
    row: &AgentDispatch,
    live: Option<&std::collections::HashSet<&str>>,
) -> pipeline_reap::WorkerLiveness {
    if row
        .session_id
        .as_deref()
        .is_some_and(|s| live.is_some_and(|ids| reap_session_is_live(ids, s)))
    {
        pipeline_reap::WorkerLiveness::Live
    } else if row.exit_code.is_some()
        || row.exited_at_ms.is_some()
        || (row.status == AgentDispatchStatus::WaitingHuman
            && row.stage.is_none()
            && row
                .session_id
                .as_deref()
                .is_some_and(|session| !session.is_empty())
            && live.is_some())
    {
        pipeline_reap::WorkerLiveness::Exited
    } else {
        pipeline_reap::WorkerLiveness::Unknown
    }
}

/// Whether `pipeline_reap::classify` reads the artifact, report or worktree
/// facts for this row. It does so only for a spawning or running row whose
/// worker has positively exited; a live or unknown worker, every other status,
/// and a running plain run (decided by its exit code) need only the row and
/// its liveness, so gathering the facts for those rows would spend about ten
/// `git` subprocesses on a result nobody reads.
fn reap_reads_artifact_facts(row: &AgentDispatch, worker: pipeline_reap::WorkerLiveness) -> bool {
    worker == pipeline_reap::WorkerLiveness::Exited
        && match row.status {
            AgentDispatchStatus::Spawning => true,
            AgentDispatchStatus::Running => {
                !pipeline_reap::is_plain_run(row.stage.as_deref(), row.artifact_path.as_deref())
            }
            _ => false,
        }
}

/// Plan from a caller-owned row snapshot. The periodic daemon uses this form
/// so no database mutex is held while `verify_facts` performs filesystem and
/// git reads for each row. Only rows whose worker has exited are verified
/// against the filesystem and git.
pub(crate) fn reap_plan_rows(
    rows: &[AgentDispatch],
    live_ids: Option<&[String]>,
    evidence: &HashMap<i64, ReapRowEvidence>,
) -> Vec<pipeline_reap::Reap> {
    // One set for the whole roster: a membership scan per row is quadratic in
    // a roster where most rows have a live session.
    let live: Option<std::collections::HashSet<&str>> =
        live_ids.map(|ids| ids.iter().map(String::as_str).collect());
    let mut bindings = HashMap::new();
    let mut plan = pipeline_reap::plan(rows, |r| {
        if is_daemon_parked_row(r) {
            return reap_facts_without_artifact(pipeline_reap::WorkerLiveness::Unknown);
        }
        let worker = reap_worker_liveness(r, live.as_ref());
        if !reap_reads_artifact_facts(r, worker) {
            return reap_facts_without_artifact(worker);
        }
        let mut verify_row = r.clone();
        if let Some(fence) = evidence.get(&r.id).and_then(|e| e.done_fence.as_ref()) {
            verify_row.stage.clone_from(&fence.stage);
            verify_row.artifact_path.clone_from(&fence.artifact_path);
            verify_row.report.clone_from(&fence.report);
        }
        let facts = verify_facts_with_report_head(
            &verify_row,
            evidence
                .get(&r.id)
                .and_then(|e| e.done_fence.as_ref())
                .and_then(|fence| fence.report_head_oid.as_deref()),
        );
        bindings.insert(r.id, facts.report_commit_binding);
        let trusted_gate_ok = if facts.tracked
            && facts.report_present
            && facts.report_gate_valid
            && facts.report_verdict == pipeline_report::Verdict::Pass
        {
            evidence
                .get(&r.id)
                .and_then(|e| e.attestation.as_ref())
                .is_some_and(|attestation| {
                    gate::trusted_gate_for(r, Some(attestation)).is_satisfied()
                })
        } else {
            false
        };
        reap_facts(&facts, worker, trusted_gate_ok)
    });
    for (reap, row) in plan.iter_mut().zip(rows) {
        if !is_daemon_parked_row(row) {
            continue;
        }
        // THE-4638: a plain run parked because its exit code was never observed
        // stays parked. Failing it here would turn the next reap into the guess
        // the park avoided.
        if row.exit_code.is_none()
            && row.exited_at_ms.is_some()
            && pipeline_reap::is_plain_run(row.stage.as_deref(), row.artifact_path.as_deref())
        {
            reap.verdict = pipeline_reap::ReapVerdict::NeedsDecision {
                why: "plain worker's exit code was never observed, so it stays parked — check its work, then `thegn dispatch set-status <row> done` or `failed`",
            };
            continue;
        }
        reap.verdict = match live.as_ref() {
            None => pipeline_reap::ReapVerdict::Unknown {
                why: "daemon liveness is unavailable; retry `thegn dispatch reap` when the daemon is reachable",
            },
            Some(ids)
                if row
                    .session_id
                    .as_deref()
                    .is_some_and(|session| {
                        !session.is_empty() && reap_session_is_live(ids, session)
                    }) =>
            {
                pipeline_reap::ReapVerdict::Live
            }
            Some(_)
                if row
                    .session_id
                    .as_deref()
                    .is_some_and(|session| !session.is_empty()) =>
            {
                pipeline_reap::ReapVerdict::MarkFailed {
                    why: "daemon-parked worker session no longer exists; close the interrupted run",
                }
            }
            Some(_) => pipeline_reap::ReapVerdict::Unknown {
                why: "daemon-parked row has no recorded session id; reconcile it by hand",
            },
        };
    }
    // THE-3400: `CloseDone` is applied without the `set-status done` door, so
    // the kind and report-binding refusals that door enforces apply here too.
    for (reap, row) in plan.iter_mut().zip(rows) {
        if reap.verdict != pipeline_reap::ReapVerdict::CloseDone {
            continue;
        }
        let plain = pipeline_reap::is_plain_run(row.stage.as_deref(), row.artifact_path.as_deref());
        let binding = if plain {
            // No artifact commit for a report to bind to; the kind check stays.
            pipeline_run::ReportCommitBinding::Unbound
        } else {
            bindings
                .get(&row.id)
                .copied()
                .unwrap_or(pipeline_run::ReportCommitBinding::Unknown)
        };
        if let Some(verdict) = reap_close_done_override(row, evidence.get(&row.id), binding) {
            reap.verdict = verdict;
        }
    }
    plan
}

/// Apply a `CloseDone` verdict. A row with a handoff is fenced on the exact
/// done-gate evidence the plan read. A plain run has none, so like
/// `agent run --track --wait` it is fenced on the run and status alone, and its
/// note (`by` names the writer) records the exit that closed it.
pub(crate) fn apply_close_done(
    db: &Db,
    run: &thegn_core::issue::DispatchRunRef,
    expected: AgentDispatchStatus,
    fence: &thegn_core::db::DoneFence,
    by: &str,
) -> Result<bool> {
    if pipeline_reap::is_plain_run(fence.stage.as_deref(), fence.artifact_path.as_deref()) {
        return db.compare_and_set_dispatch_status_run(
            run,
            expected,
            AgentDispatchStatus::Done,
            Some(&format!("{by}: plain worker exited 0")),
        );
    }
    db.compare_and_set_dispatch_status_run_fenced(run, expected, fence, None)
}

/// Printed by a human-mode `dispatch reap` when the daemon cannot be reached.
const REAP_NO_DAEMON_NOTE: &str = "note: daemon liveness is unavailable — rows without a durable exit stamp stay \
     unknown. Retry when the daemon is reachable, or reconcile those rows by hand.";

fn reap(cfg: &Config, apply: bool, json: bool) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let live_ids = rt.block_on(live_session_ids(cfg));
    let daemon_up = live_ids.is_some();
    let db = Db::open()?;
    let (plan, run_refs, evidence) = reap_plan(&db, live_ids.as_deref())?;
    let summary = pipeline_reap::summarize(&plan);

    if json {
        let items: Vec<_> = plan
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "verdict": r.verdict.token(),
                    "why": match &r.verdict {
                        pipeline_reap::ReapVerdict::MarkFailed { why }
                        | pipeline_reap::ReapVerdict::Park { why }
                        | pipeline_reap::ReapVerdict::NeedsDecision { why }
                        | pipeline_reap::ReapVerdict::Unknown { why } => Some(*why),
                        _ => None,
                    },
                })
            })
            .collect();
        super::emit_json(&serde_json::json!({
            "daemon_reachable": daemon_up,
            "applied": apply,
            "rows": items,
            "summary": {
                "live": summary.live,
                "unknown": summary.unknown,
                "close_done": summary.close_done,
                "mark_failed": summary.mark_failed,
                "park": summary.park,
                "needs_decision": summary.needs_decision,
            },
        }))?;
    } else {
        if !daemon_up {
            outln!("{REAP_NO_DAEMON_NOTE}");
        }
        for r in &plan {
            match &r.verdict {
                pipeline_reap::ReapVerdict::Live => outln!("  {} live", r.id),
                pipeline_reap::ReapVerdict::Unknown { why } => {
                    outln!("  {} unknown: {}", r.id, reap_human_why(why));
                }
                pipeline_reap::ReapVerdict::MarkFailed { why }
                | pipeline_reap::ReapVerdict::Park { why }
                | pipeline_reap::ReapVerdict::NeedsDecision { why } => {
                    outln!("  {} {}: {}", r.id, r.verdict.token(), reap_human_why(why));
                }
                v => outln!("  {} {}", r.id, v.token()),
            }
        }
        outln!(
            "\n{} live, {} unknown, {} to close done, {} to mark failed, {} to park, {} need a decision",
            summary.live,
            summary.unknown,
            summary.close_done,
            summary.mark_failed,
            summary.park,
            summary.needs_decision
        );
        if !apply && summary.actionable() > 0 {
            outln!(
                "(dry run — pass --apply to perform the {} unambiguous transition(s))",
                summary.actionable()
            );
        }
    }

    if !apply {
        return Ok(());
    }
    apply_reap_plan_with_output(&db, &plan, &run_refs, &evidence, !json)
}

#[cfg(test)]
#[cfg(test)]
pub(crate) fn apply_reap_plan(
    db: &Db,
    plan: &[pipeline_reap::Reap],
    run_refs: &HashMap<i64, thegn_core::issue::DispatchRunRef>,
    evidence: &HashMap<i64, ReapRowEvidence>,
) -> Result<()> {
    apply_reap_plan_with_output(db, plan, run_refs, evidence, true)
}

fn apply_reap_plan_with_output(
    db: &Db,
    plan: &[pipeline_reap::Reap],
    run_refs: &HashMap<i64, thegn_core::issue::DispatchRunRef>,
    evidence: &HashMap<i64, ReapRowEvidence>,
    emit: bool,
) -> Result<()> {
    let say = |line: String| {
        if emit {
            outln!("{line}");
        }
    };
    for r in plan {
        match &r.verdict {
            pipeline_reap::ReapVerdict::CloseDone => {
                // Unforced `done`: the artifact is committed and a report
                // exists, or a plain run exited 0.
                let Some(run) = run_refs.get(&r.id) else {
                    say(format!(
                        "dispatch {} skipped (run changed or spawning; decide by hand)",
                        r.id
                    ));
                    continue;
                };
                let Some(fence) = evidence.get(&r.id).and_then(|row| row.done_fence.as_ref())
                else {
                    say(format!(
                        "dispatch {} skipped (done-gate evidence changed or unavailable)",
                        r.id
                    ));
                    continue;
                };
                if apply_close_done(db, run, r.observed_status, fence, "reaped")? {
                    say(format!("dispatch {} → done", r.id));
                } else {
                    say(format!(
                        "dispatch {} skipped (run changed or spawning; decide by hand)",
                        r.id
                    ));
                }
            }
            pipeline_reap::ReapVerdict::MarkFailed { why } => {
                let Some(run) = run_refs.get(&r.id) else {
                    say(format!(
                        "dispatch {} skipped (run changed or spawning; decide by hand)",
                        r.id
                    ));
                    continue;
                };
                let note = format!("reaped: {why}");
                let applied = match evidence.get(&r.id).and_then(|row| row.park_note_id) {
                    Some(park_note_id) => db.compare_and_set_dispatch_status_run_note_fenced(
                        run,
                        r.observed_status,
                        AgentDispatchStatus::Failed,
                        park_note_id,
                        Some(&note),
                    )?,
                    None => db.compare_and_set_dispatch_status_run(
                        run,
                        r.observed_status,
                        AgentDispatchStatus::Failed,
                        Some(&note),
                    )?,
                };
                if applied {
                    say(format!("dispatch {} → failed", r.id));
                } else {
                    say(format!(
                        "dispatch {} skipped (run changed or spawning; decide by hand)",
                        r.id
                    ));
                }
            }
            pipeline_reap::ReapVerdict::Park { why } => {
                let parked = match run_refs.get(&r.id) {
                    Some(run) => db.compare_and_set_dispatch_status_run(
                        run,
                        r.observed_status,
                        AgentDispatchStatus::WaitingHuman,
                        Some(&format!("reaped: {why}")),
                    )?,
                    None => false,
                };
                if parked {
                    say(format!("dispatch {} → waiting_human", r.id));
                } else {
                    say(format!(
                        "dispatch {} skipped (run changed or spawning; decide by hand)",
                        r.id
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Live (non-tombstone) session ids. `None` means liveness could not be
/// established; an available empty list remains a real observation.
async fn live_session_ids(cfg: &Config) -> Option<Vec<String>> {
    const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    query_live_sessions(
        QUERY_TIMEOUT,
        || async {
            let client = crate::cmd::session::connect(cfg).await?;
            crate::daemon::client::verify_local_daemon_for_roster(
                client,
                &crate::daemon::scope_aliases(),
            )
            .await
        },
        |client| async move {
            let sessions = client.sessions().await?;
            Ok(sessions
                .into_iter()
                .filter(|s| s.exited_at_ms.is_none())
                .map(|s| s.id)
                .collect())
        },
    )
    .await
}

async fn query_live_sessions<C, CFut, Client, L, LFut>(
    timeout: std::time::Duration,
    connect: C,
    list: L,
) -> Option<Vec<String>>
where
    C: FnOnce() -> CFut,
    CFut: std::future::Future<Output = anyhow::Result<Client>>,
    L: FnOnce(Client) -> LFut,
    LFut: std::future::Future<Output = anyhow::Result<Vec<String>>>,
{
    match tokio::time::timeout(timeout, async {
        let client = connect().await?;
        list(client).await
    })
    .await
    {
        Ok(Ok(ids)) => Some(ids),
        Ok(Err(error)) => {
            tracing::debug!(target: "thegn::pipeline", %error, "reap could not query daemon liveness");
            None
        }
        Err(_) => {
            tracing::debug!(target: "thegn::pipeline", "reap daemon liveness query timed out");
            None
        }
    }
}

fn verify(id: i64, json: bool) -> Result<()> {
    let db = Db::open()?;
    let row = db
        .get_dispatch(id)?
        .ok_or_else(|| anyhow::anyhow!("no dispatch with id {id}"))?;
    let report_head = db.dispatch_report_head(id)?;
    let facts = verify_facts_with_report_head(&row, report_head.as_deref());
    let mut report = pipeline_run::verify_report(&facts);
    let latest = db.latest_gate_attestation(id)?;
    let trusted = gate::trusted_gate_for(&row, latest.as_ref());
    apply_trusted_gate_verdict(id, &mut report, &trusted);
    if json {
        // One flat document — the report plus the row id — so a supervisor can
        // grep `"ok":false` / `"id":12` from a single line.
        let mut v = serde_json::to_value(&report)?;
        v["id"] = serde_json::json!(id);
        v["trusted_gate"] = serde_json::json!({
            "state": trusted.token(),
            "detail": trusted.detail(id),
            "attestation_id": latest.as_ref().map(|attestation| attestation.id),
        });
        v["worker_gate_claim"] = serde_json::json!("non-authoritative");
        super::emit_json(&v)?;
    } else {
        let (a, warnings, reasons) = verify_human_text(
            report.artifact.as_deref(),
            &report.warnings,
            &report.reasons,
        );
        outln!(
            "dispatch {id}  artifact {a}  exists={} tracked={} dirty={} worktree={} report={}  ok={}",
            yes_no(report.exists),
            yes_no(report.tracked),
            yes_no(report.dirty),
            worktree_state_name(report.worktree_state.as_ref()),
            yes_no(report.report_present),
            yes_no(report.ok)
        );
        outln!("  trusted gate: {}", trusted.detail(id));
        outln!("  worker gate claim: non-authoritative");
        for warning in &warnings {
            outln!("  warning: {warning}");
        }
        for r in &reasons {
            outln!("  - {r}");
        }
    }
    // Not-yet is retryable, not an error — the same convention `session wait`
    // uses for a timeout: a supervisor may simply poll again later.
    if !report.ok {
        std::process::exit(crate::cmd::EXIT_RETRYABLE);
    }
    Ok(())
}

/// Make `dispatch verify`'s completion verdict include the trusted runner
/// result. The core report parser intentionally treats worker gate text as a
/// claim; this host-side check is the authority for artifact-bearing rows.
fn apply_trusted_gate_verdict(
    row: i64,
    report: &mut pipeline_run::VerifyReport,
    trusted: &thegn_core::pipeline_gate_attest::TrustedGate,
) {
    if report.artifact.is_some() && !trusted.is_satisfied() {
        report.ok = false;
        report.reasons.push(trusted.detail(row));
        report
            .refusals
            .push(pipeline_run::VerifyRefusal::TrustedGateUnproven);
    }
}

fn worktree_state_name(state: Option<&pipeline_run::WorktreeState>) -> &'static str {
    match state {
        Some(pipeline_run::WorktreeState::Clean) => "clean",
        Some(pipeline_run::WorktreeState::Dirty) => "dirty",
        Some(pipeline_run::WorktreeState::Unknown) => "unknown",
        None => "not_observed",
    }
}

fn reap_human_why(why: &str) -> String {
    pipeline_report::display_cell(why)
}

fn verify_human_text(
    artifact: Option<&str>,
    warnings: &[String],
    reasons: &[String],
) -> (String, Vec<String>, Vec<String>) {
    (
        pipeline_report::display_cell(artifact.unwrap_or("-")),
        warnings
            .iter()
            .map(|warning| pipeline_report::display_cell(warning))
            .collect(),
        reasons
            .iter()
            .map(|reason| pipeline_report::display_cell(reason))
            .collect(),
    )
}

fn wait_human_text(stage: &str, report: Option<&str>) -> (String, Option<String>) {
    (
        pipeline_report::display_cell(stage),
        report
            .filter(|text| !text.trim().is_empty())
            .map(display_multiline),
    )
}

/// `dispatch report <id> --text <text>` — write/overwrite the worker's
/// structured handoff report on a roster row (THE-88). Validates through
/// `pipeline_report::report_text` (empty/oversize errors surface verbatim),
/// row must exist, writes via `db.set_dispatch_report`.
fn report(cfg: &Config, id: i64, text: &str, json: bool) -> Result<()> {
    let db = Db::open()?;
    let worktree = crate::cmd::resolve_worktree(None);
    let text = crate::cmd::scrub::scrub_outgoing(cfg, &worktree, "report", text)?;
    write_report(&db, id, &text, json)
}

/// THE-88 — the DB-bound half of `dispatch report`. Validated text → row.
pub(crate) fn write_report(db: &Db, id: i64, text: &str, json: bool) -> Result<()> {
    let recorded = record_report(db, id, text)?;
    print_report_outcome(id, &recorded.validated, recorded.ungated, json)
}

fn print_report_outcome(id: i64, validated: &str, ungated: bool, json: bool) -> Result<()> {
    if json {
        let mut v = serde_json::json!({
            "id": id,
            "report": validated,
            "bytes": validated.len(),
        });
        if ungated {
            v["pass_without_gate_evidence"] = serde_json::json!(true);
        }
        super::emit_json(&v)?;
        return Ok(());
    }
    outln!(
        "report recorded on dispatch {} ({} chars)",
        id,
        validated.chars().count()
    );
    if ungated {
        outln!(
            "note: this report reads as PASS but cites no gate result. A PASS means the \
             queue-boundary suite is green — add a line like\n  gate: cargo nextest run \
             --workspace -- <N> passed, <M> skipped\nScoped suites do not run the \
             workspace-level coverage tests the fold gate rejects branches on."
        );
    }
    Ok(())
}

pub(crate) struct RecordedReport {
    pub validated: String,
    pub ungated: bool,
}

pub(crate) fn record_report(db: &Db, id: i64, text: &str) -> Result<RecordedReport> {
    // Read the run FIRST: everything observed after it is fenced to this run.
    let run = db
        .dispatch_run_ref(id)?
        .ok_or_else(|| anyhow::anyhow!("roster row {id} does not exist"))?;
    record_report_for_run(db, &run, text)
}

/// File a report fenced to a run the CALLER already observed (the daemon
/// worker door passes the run its capability token was minted for), so a
/// republish between verification and the write cannot land the report on the
/// newer run.
pub(crate) fn record_report_for_run(
    db: &Db,
    run: &thegn_core::issue::DispatchRunRef,
    text: &str,
) -> Result<RecordedReport> {
    record_report_with(db, run, text, &mut || {})
}

/// `record_report_for_run` with a seam between the HEAD read and the fenced
/// write, so tests can republish the run inside that window.
fn record_report_with(
    db: &Db,
    run: &thegn_core::issue::DispatchRunRef,
    text: &str,
    between: &mut dyn FnMut(),
) -> Result<RecordedReport> {
    let id = run.id;
    let validated = pipeline_report::report_text(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let row = db
        .get_dispatch(id)?
        .ok_or_else(|| anyhow::anyhow!("roster row {id} does not exist"))?;
    let worktree = std::path::Path::new(&row.worktree_path);
    let head_oid = match git_text_local(worktree, &["rev-parse", "--verify", "HEAD"]) {
        Ok(oid) if !oid.is_empty() => Some(oid),
        Ok(_) => None,
        Err(error) => {
            note_git_read_failure("rev-parse --verify HEAD", worktree, &error);
            None
        }
    };
    between();
    db.set_dispatch_report_for_run(run, &validated, head_oid.as_deref())?;
    let ungated = pipeline_report::pass_without_gate_evidence(&validated);
    Ok(RecordedReport { validated, ungated })
}

/// `dispatch note <id> --text <text>` — append a progress note to a row's
/// queue (THE-88). Validates through `pipeline_report::note_text`
/// (empty/oversize errors surface verbatim), row must exist, writes via
/// `db.append_dispatch_note`. Returns the new note's id and timestamp.
fn note(id: i64, text: &str, json: bool) -> Result<()> {
    let db = Db::open()?;
    write_note(&db, id, text, json)
}

/// THE-88 — the DB-bound half of `dispatch note`.
pub(crate) fn write_note(db: &Db, id: i64, text: &str, json: bool) -> Result<()> {
    let validated = pipeline_report::note_text(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    let note = match db.append_dispatch_note_record(id, &validated) {
        Ok(note) => note,
        Err(error) => {
            if json && let Some(quota) = error.downcast_ref::<DispatchNoteQuotaExceeded>() {
                super::emit_json(&note_quota_error_json(id, quota))?;
            }
            return Err(error);
        }
    };
    if json {
        super::emit_json(&note_json(id, &note))?;
    } else {
        outln!(
            "note recorded on dispatch {} ({} chars)",
            id,
            validated.chars().count()
        );
    }
    Ok(())
}

fn note_quota_error_json(id: i64, quota: &DispatchNoteQuotaExceeded) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "error": "note_quota_exceeded",
        "kind": match quota.kind {
            NoteQuotaKind::Count => "count",
            NoteQuotaKind::Bytes => "bytes",
            NoteQuotaKind::Rate => "rate",
        },
        "notes": quota.notes,
        "bytes": quota.bytes,
        "retry_after_ms": quota.retry_after_ms,
    })
}

fn note_json(id: i64, note: &DispatchNote) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "note": &note.text,
        "note_id": note.id,
        "created_at_ms": note.created_at_ms,
    })
}

/// How many newest notes `dispatch status` loads per row. Row mode prints the
/// newest 20; the roster forms show only the latest note of each row (the count
/// comes from its own query), so loading 20 bodies for every row of a roster
/// page would read text that is never shown.
fn status_note_fetch_limit(row_mode: bool) -> usize {
    if row_mode { 20 } else { 1 }
}

/// The row-mode status display is bounded to the newest notes. The digest
/// itself receives the bounded suffix; `read_status` supplies the full
/// matching count separately from SQL.
fn newest_status_notes(notes: &[DispatchNote]) -> &[DispatchNote] {
    if notes.len() > 20 {
        &notes[notes.len() - 20..]
    } else {
        notes
    }
}

/// `dispatch status [row] [--since <epoch-ms>] [--all] [--json]` — the
/// on-demand status summary (THE-88, `/btw`). Composes with
/// `pipeline_report::digest`: without `row` → active rows only
/// (`is_active()`), `--all` → every row; with `row` → that row (error
/// naming the id when unknown), report verbatim + notes since `--since`
/// (default all, count plus newest 20 via bounded SQL queries). JSON: the
/// digest array (row mode: one digest + `notes` array). Human: one line
/// per row `id status stage issue notes=N last=<truncated latest>` and, in
/// row mode, the report body printed verbatim under a `report:` line.
fn status(
    row: Option<i64>,
    since_ms: Option<i64>,
    all: bool,
    page: HistoryPage,
    json: bool,
) -> Result<()> {
    let db = Db::open()?;
    read_status(&db, row, since_ms, all, page, json)
}

/// THE-88 — the DB-bound half of `dispatch status`. Tests exercise the
/// digest composition through this entry point against a tempdir DB.
fn read_status(
    db: &Db,
    row: Option<i64>,
    since_ms: Option<i64>,
    all: bool,
    page: HistoryPage,
    json: bool,
) -> Result<()> {
    let (rows, truncated) = if let Some(id) = row {
        (
            match db.get_dispatch(id)? {
                Some(row) => vec![row],
                None => {
                    anyhow::bail!("no dispatch with id {id}");
                }
            },
            false,
        )
    } else if all {
        db.dispatch_history_page(page.before, page.limit)?
    } else {
        (
            bounded_rows(db, &ACTIVE_STATUSES, "dispatch status shows")?.0,
            false,
        )
    };

    let row_mode = row.is_some();
    let overrides = db.dispatch_overrides()?;
    let (notes_map, note_counts) = load_status_notes(db, &rows, since_ms, row_mode)?;
    let mut digests = pipeline_report::digest(&rows, &notes_map, since_ms);
    for digest in &mut digests {
        digest.note_count = note_counts.get(&digest.id).copied().unwrap_or_default();
    }
    if json {
        if row_mode {
            let digest = digests.into_iter().next().ok_or_else(|| {
                anyhow::anyhow!("selected dispatch row produced no status digest")
            })?;
            let mut v = serde_json::to_value(&digest)?;
            let row_id =
                row.ok_or_else(|| anyhow::anyhow!("row-mode status lost its selected row"))?;
            let notes =
                newest_status_notes(notes_map.get(&row_id).map(Vec::as_slice).unwrap_or(&[]))
                    .iter()
                    .map(|n| {
                        serde_json::json!({
                            "id": n.id,
                            "dispatch_id": n.dispatch_id,
                            "created_at_ms": n.created_at_ms,
                            "text": n.text,
                        })
                    })
                    .collect::<Vec<_>>();
            let notes_shown = notes.len();
            v["notes"] = serde_json::Value::Array(notes);
            attach_note_quota_status(&mut v, digest.note_count, notes_shown);
            annotate_override(&mut v, overrides.get(&digest.id));
            super::emit_json(&v)?;
        } else {
            let mut values = digests
                .iter()
                .map(serde_json::to_value)
                .collect::<serde_json::Result<Vec<_>>>()?;
            for (value, digest) in values.iter_mut().zip(&digests) {
                annotate_override(value, overrides.get(&digest.id));
            }
            super::emit_json(&values)?;
        }
    } else {
        for digest in &digests {
            let latest = digest
                .latest_note
                .as_ref()
                .map(|(_, text)| text.as_str())
                .unwrap_or("-");
            let latest = note_cell(Some(latest));
            let forced = if let Some(entry) = overrides.get(&digest.id) {
                format!(" forced={}", pipeline_report::display_cell(&entry.reason))
            } else {
                String::new()
            };
            outln!(
                "{} {} {} {} notes={} last={}{}",
                digest.id,
                digest.status,
                pipeline_report::display_cell(digest.stage.as_deref().unwrap_or("-")),
                pipeline_report::display_cell(&digest.issue_id),
                digest.note_count,
                latest,
                forced
            );
        }
        if row_mode {
            if let Some(report) = digests.first().and_then(|d| d.report.as_deref()) {
                outln!("report:");
                outln!("{}", display_multiline(report));
            }
            outln!("notes:");
            if let Some(row_id) = row
                && let Some(all_notes) = notes_map.get(&row_id)
            {
                for note in newest_status_notes(all_notes) {
                    for line in note.text.lines() {
                        outln!("- {}", pipeline_report::display_cell(line));
                    }
                }
            }
        }
    }
    if truncated && let Some(hint) = history_cursor_hint("dispatch status --all", &rows) {
        thegn_core::msg::warn(&hint);
    }
    Ok(())
}

/// Load the bounded notes and full matching counts for one status page. Row
/// mode gets the newest 20 notes for its one row; roster forms get only the
/// latest note per row (the count comes from its own query).
#[allow(clippy::type_complexity)]
fn load_status_notes(
    db: &Db,
    rows: &[AgentDispatch],
    since_ms: Option<i64>,
    row_mode: bool,
) -> Result<(HashMap<i64, Vec<DispatchNote>>, HashMap<i64, usize>)> {
    let note_limit = status_note_fetch_limit(row_mode);
    let mut notes_map = HashMap::with_capacity(rows.len());
    let mut note_counts = HashMap::with_capacity(rows.len());
    for r in rows {
        note_counts.insert(r.id, db.dispatch_note_count(r.id, since_ms)?);
        notes_map.insert(r.id, db.newest_dispatch_notes(r.id, since_ms, note_limit)?);
    }
    Ok((notes_map, note_counts))
}

fn attach_note_quota_status(value: &mut serde_json::Value, notes_total: usize, notes_shown: usize) {
    value["notes_total"] = serde_json::json!(notes_total);
    value["notes_shown"] = serde_json::json!(notes_shown);
    value["truncated"] = serde_json::json!(notes_total > notes_shown);
    value["quota"] = serde_json::json!({
        "max_notes": pipeline_report::NOTE_MAX_PER_ROW,
        "max_bytes": pipeline_report::NOTE_MAX_BYTES_PER_ROW,
    });
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// `dispatch wait` — the one dispatch verb that needs the daemon. The roster
/// read and the candidate selection stay synchronous and BEFORE the connect:
/// a selection error (unknown row, nothing active) is answerable from the
/// local roster alone and must not require a running daemon.
fn wait(cfg: &Config, row: Option<i64>, any: bool, timeout: Option<i64>, json: bool) -> Result<()> {
    validate_wait_timeout(row, any, timeout)?;
    let db = Db::open()?;
    let rows = wait_rows(&db, row)?;
    let targets = pipeline_run::wait_candidates(&rows, row)
        .map_err(|error| crate::public_refusal(error.to_string()))?;
    let targets = fence_wait_targets(&db, targets)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(wait_wake(cfg, targets, timeout, json))
}

fn wait_rows(db: &Db, row: Option<i64>) -> Result<Vec<AgentDispatch>> {
    if let Some(id) = row {
        return Ok(db.get_dispatch(id)?.into_iter().collect());
    }
    bounded_rows(
        db,
        &[AgentDispatchStatus::Spawning, AgentDispatchStatus::Running],
        "dispatch wait --any covers",
    )
    .map(|(rows, _)| rows)
}

fn fence_wait_targets(db: &Db, targets: Vec<WaitTarget>) -> Result<Vec<FencedWaitTarget>> {
    targets
        .into_iter()
        .map(|target| {
            let run = db
                .dispatch_run_ref(target.id)
                .map_err(|error| {
                    anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
                        "could not fence dispatch {} before wait: {error}",
                        target.id
                    )))
                })?
                .ok_or_else(|| {
                    anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
                        "dispatch {} disappeared before wait; retry",
                        target.id
                    )))
                })?;
            if run.session_id != target.session_id {
                return Err(anyhow::Error::new(crate::cmd::Retryable(anyhow::anyhow!(
                    "dispatch {} changed session before wait; retry",
                    target.id
                ))));
            }
            Ok(FencedWaitTarget {
                target,
                run_gen: run.run_gen,
            })
        })
        .collect()
}

fn validate_wait_timeout(row: Option<i64>, any: bool, timeout: Option<i64>) -> Result<()> {
    if timeout.is_some_and(|ms| ms <= 0) {
        return Err(crate::public_refusal(
            "dispatch wait --timeout must be greater than zero milliseconds",
        ));
    }
    // A row-less wait is the --any form, including the documented default when
    // neither --row nor --any is supplied. It is used by background monitors,
    // so an omitted timeout must never create an unbounded supervisor wait.
    if row.is_none() && timeout.is_none() {
        let form = if any { "--any" } else { "without --row" };
        return Err(crate::public_refusal(format!(
            "dispatch wait {form} requires --timeout"
        )));
    }
    Ok(())
}

/// Read `(report, artifact_path)` for a roster row by id — the wake-time
/// fact fetch (THE-88). Both are `None` only when the row has been reaped
/// between the daemon's exit and our DB read: a missing row is the wake's own
/// answer (the tombstone fired), the caller still gets a clean wake. Database
/// open/query failures remain errors so they cannot look like a worker with no
/// report.
fn row_report_artifact(id: i64) -> Result<(Option<String>, Option<String>)> {
    let db = Db::open()?;
    row_report_artifact_db(&db, id)
}

/// THE-88 — the DB-bound half of `row_report_artifact`. The unit tests
/// exercise this directly against a tempdir DB.
pub(crate) fn row_report_artifact_db(db: &Db, id: i64) -> Result<(Option<String>, Option<String>)> {
    row_report_artifact_from(db.get_dispatch(id))
}

fn row_report_artifact_from(
    row: Result<Option<AgentDispatch>>,
) -> Result<(Option<String>, Option<String>)> {
    match row {
        Ok(Some(row)) => Ok((row.report, row.artifact_path)),
        Ok(None) => Ok((None, None)),
        Err(e) => Err(e),
    }
}

/// The daemon's wait endpoint reports a reaped session as HTTP 404. Every
/// other control error is infrastructure or protocol failure and must remain
/// retryable rather than becoming a false worker completion.
fn classify_wait_outcome(
    outcome: anyhow::Result<serde_json::Value>,
) -> Result<(bool, Option<i64>, bool)> {
    match outcome {
        Ok(v) => {
            let matched = v
                .get("matched")
                .and_then(|m| m.as_bool())
                .ok_or_else(|| anyhow::anyhow!("malformed wait response: {v}"))?;
            let exit_code = match v.get("exit_code") {
                None | Some(serde_json::Value::Null) => None,
                Some(code) => Some(
                    code.as_i64()
                        .ok_or_else(|| anyhow::anyhow!("malformed wait response: {v}"))?,
                ),
            };
            Ok((matched, exit_code, false))
        }
        Err(e) if is_reaped_wait_error(&e) => Ok((true, None, true)),
        Err(e) => Err(e),
    }
}

fn is_reaped_wait_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
        .is_some_and(|e| e.status() == 404)
}

/// The selected session and generation this wait candidate belongs to.
#[derive(Debug, Clone)]
struct FencedWaitTarget {
    target: WaitTarget,
    run_gen: i64,
}

/// Does a gone wake carry a verified handoff?
///
/// A gone session is not evidence of a handoff. Verify the exact current row
/// using the same completion facts as `dispatch verify`, then fence the result
/// against the selected session and generation.
/// Artifactless plain rows retain their report-based handoff semantics;
/// artifactless pipeline reservations are unverified candidates.
fn wake_handoff(
    db: Result<Db>,
    target: &FencedWaitTarget,
) -> (pipeline_run::HandoffOutcome, Option<String>, Option<String>) {
    let unknown = || {
        (
            pipeline_run::HandoffOutcome::InfrastructureUnknown,
            None,
            None,
        )
    };
    let Ok(db) = db else { return unknown() };
    let row = match db.get_dispatch(target.target.id) {
        Ok(Some(row)) => row,
        Ok(None) | Err(_) => return unknown(),
    };
    let same_run = |row: &AgentDispatch| {
        row.session_id.as_deref() == Some(target.target.session_id.as_str())
            && db.dispatch_run_ref(target.target.id).is_ok_and(|current| {
                current.is_some_and(|run| {
                    run.session_id == target.target.session_id && run.run_gen == target.run_gen
                })
            })
    };
    if !same_run(&row) {
        return unknown();
    }
    let report = row.report.clone();
    let artifact = row.artifact_path.clone();
    let report_head = match db.dispatch_report_head(target.target.id) {
        Ok(head) => head,
        Err(_) => return unknown(),
    };
    let facts = verify_facts_with_report_head(&row, report_head.as_deref());
    let verdict = pipeline_run::verify_report(&facts);
    let outcome = if facts.worktree_state == Some(pipeline_run::WorktreeState::Unknown) {
        pipeline_run::HandoffOutcome::InfrastructureUnknown
    } else if facts.artifact.is_none() && facts.stage.is_none() {
        if facts.report_present {
            pipeline_run::HandoffOutcome::VerifiedHandoff
        } else {
            pipeline_run::HandoffOutcome::Absent
        }
    } else if verdict.ok && facts.report_commit_binding == pipeline_run::ReportCommitBinding::Bound
    {
        pipeline_run::HandoffOutcome::VerifiedHandoff
    } else if facts.report_commit_binding == pipeline_run::ReportCommitBinding::Unknown {
        pipeline_run::HandoffOutcome::InfrastructureUnknown
    } else if facts.stage.is_some() && facts.artifact.is_none() {
        pipeline_run::HandoffOutcome::UnverifiedCandidate
    } else if !facts.exists && !facts.report_present {
        pipeline_run::HandoffOutcome::Absent
    } else {
        pipeline_run::HandoffOutcome::UnverifiedCandidate
    };
    let current = match db.get_dispatch(target.target.id) {
        Ok(Some(row)) => row,
        Ok(None) | Err(_) => return unknown(),
    };
    let current_report_head = match db.dispatch_report_head(target.target.id) {
        Ok(head) => head,
        Err(_) => return unknown(),
    };
    if !same_run(&current)
        || current.worktree_path != row.worktree_path
        || current.artifact_path != row.artifact_path
        || current.report != row.report
        || current_report_head != report_head
    {
        return unknown();
    }
    (outcome, report, artifact)
}

/// Bound one daemon wait by the caller's `--timeout`. The daemon starts its
/// own timer after this one, so this local timer normally fires first; that is
/// the same answer the daemon would give (`matched: false`, a timeout), not a
/// control failure, so the remaining targets keep waiting and an all-timeout
/// wait still prints the documented timeout output and exits 2.
async fn bounded_wait<F>(ms: i64, wait: F) -> anyhow::Result<serde_json::Value>
where
    F: std::future::Future<Output = anyhow::Result<serde_json::Value>>,
{
    match tokio::time::timeout(std::time::Duration::from_millis(ms.max(0) as u64), wait).await {
        Ok(out) => out,
        Err(_) => Ok(serde_json::json!({ "matched": false })),
    }
}

/// One daemon `exited` wait per target, each bounded by `timeout` when given.
/// Dropping the returned set cancels the waits still pending.
fn spawn_exit_waits(
    client: thegn_svc::control::client::ControlClient,
    targets: Vec<FencedWaitTarget>,
    timeout: Option<i64>,
) -> tokio::task::JoinSet<(FencedWaitTarget, anyhow::Result<serde_json::Value>)> {
    // The client is shared behind an Arc.
    let client = std::sync::Arc::new(client);
    let mut set = tokio::task::JoinSet::new();
    for t in targets {
        let client = client.clone();
        set.spawn(async move {
            let out = match timeout {
                Some(ms) => {
                    bounded_wait(
                        ms,
                        client.wait(
                            &t.target.session_id,
                            serde_json::json!({ "kind": "exited" }),
                            Some(ms),
                        ),
                    )
                    .await
                }
                None => {
                    client
                        .wait(
                            &t.target.session_id,
                            serde_json::json!({ "kind": "exited" }),
                            None,
                        )
                        .await
                }
            };
            (t, out)
        });
    }
    set
}

async fn wait_wake(
    cfg: &Config,
    targets: Vec<FencedWaitTarget>,
    timeout: Option<i64>,
    json: bool,
) -> Result<()> {
    let client = match crate::cmd::session::connect(cfg).await {
        Ok(c) => c,
        Err(e) => {
            if json {
                outln!("{}", serde_json::json!({ "error": "no_daemon" }));
            }
            return Err(e);
        }
    };
    let mut set = spawn_exit_waits(client, targets, timeout);
    // The first wake wins and dropping the set cancels the remaining waits
    // (JoinSet's cancel-on-drop). A `matched: false` is a timeout answer, not a
    // wake: keep listening for the others until every target has answered, so
    // one target timing out a beat before another exits still wakes us.
    while let Some(joined) = set.join_next().await {
        let (t, outcome) = joined.map_err(|e| anyhow::anyhow!("wait task failed: {e}"))?;
        // Only a daemon HTTP 404 means the selected session was reaped after
        // selection. Preserve all other control/protocol errors and mark them
        // retryable so the monitor cannot advance on a false wake.
        let (matched, exit_code, gone) = classify_wait_outcome(outcome)
            .map_err(|e| anyhow::Error::new(crate::cmd::Retryable(e)))?;
        if !matched {
            continue;
        }
        // Read and verify the current row at wake time, then fence the result
        // against the exact session/run generation selected before waiting.
        let (handoff, report, artifact) = if gone {
            wake_handoff(Db::open(), &t)
        } else {
            let (report, artifact) = row_report_artifact(t.target.id)
                .map_err(|e| anyhow::Error::new(crate::cmd::Retryable(e)))?;
            (pipeline_run::HandoffOutcome::Absent, report, artifact)
        };
        if json {
            let mut v = serde_json::json!({
                "row": t.target.id,
                "session": t.target.session_id,
                "stage": t.target.stage,
                "issue": t.target.issue_id,
                "exit_code": exit_code,
                "matched": true,
                "report": report,
                "artifact": artifact,
            });
            if gone {
                v["gone"] = serde_json::json!(true);
                v["handoff_outcome"] = serde_json::json!(handoff);
                v["handoff_present"] = serde_json::json!(handoff.handoff_present());
            }
            super::emit_json(&v)?;
            if gone && handoff == pipeline_run::HandoffOutcome::InfrastructureUnknown {
                std::process::exit(crate::cmd::EXIT_RETRYABLE);
            }
            return Ok(());
        }
        let (stage, report) =
            wait_human_text(t.target.stage.as_deref().unwrap_or("-"), report.as_deref());
        match (gone, exit_code) {
            (true, _) => outln!(
                "dispatch {} ({}) session is gone: {}",
                t.target.id,
                stage,
                handoff_message(handoff)
            ),
            (false, Some(code)) => outln!("dispatch {} ({}) exited {code}", t.target.id, stage),
            // Matched but unreapable — the same `?` `session list` prints.
            (false, None) => outln!("dispatch {} ({}) exited ?", t.target.id, stage),
        }
        // Print the report under the exited line — the Lead reads it and
        // nothing else. A missing/blank report prints nothing: the empty
        // line keeps the human output one event per wake.
        if let Some(text) = report.as_deref() {
            outln!("report:");
            outln!("{text}");
        }
        if gone && handoff == pipeline_run::HandoffOutcome::InfrastructureUnknown {
            std::process::exit(crate::cmd::EXIT_RETRYABLE);
        }
        return Ok(());
    }
    // Every target answered `matched: false` — either the local deadline or
    // the daemon-side timeout fired.
    if json {
        super::emit_json(&serde_json::json!({ "matched": false }))?;
    } else {
        outln!("timeout waiting on the dispatch wake");
    }
    std::process::exit(crate::cmd::EXIT_RETRYABLE);
}

/// `dispatch wait --rows … --all` — the join. Like the single-row form, the
/// roster read and the selection stay synchronous and before the connect, so
/// an unknown row is refused before any waiting starts and a join whose rows
/// all finished already answers from the roster without a daemon.
fn wait_all(cfg: &Config, ids: &[i64], timeout: Option<i64>, json: bool) -> Result<()> {
    if timeout.is_some_and(|ms| ms <= 0) {
        return Err(crate::public_refusal(
            "dispatch wait --timeout must be greater than zero milliseconds",
        ));
    }
    let db = Db::open()?;
    let (rows, live) = join_selection(&db, ids)?;
    let rt = tokio::runtime::Runtime::new()?;
    let rows = rt.block_on(wait_join(cfg, rows, live, timeout, json))?;
    let infrastructure_unknown = rows
        .iter()
        .any(|r| r.handoff == Some(pipeline_run::HandoffOutcome::InfrastructureUnknown));
    let running = join_running(&rows);
    if json {
        super::emit_json(&join_json(&rows))?;
    } else {
        for line in join_human(&rows) {
            outln!("{line}");
        }
    }
    if !running.is_empty() || infrastructure_unknown {
        std::process::exit(crate::cmd::EXIT_RETRYABLE);
    }
    Ok(())
}

/// One listed row's state in a join.
#[derive(Debug, Clone)]
struct JoinRow {
    target: WaitTarget,
    /// False only for a row still running when the timeout fired.
    exited: bool,
    exit_code: Option<i64>,
    /// The daemon had already reaped the session (HTTP 404 on the wait).
    gone: bool,
    handoff: Option<pipeline_run::HandoffOutcome>,
    report: Option<String>,
    artifact: Option<String>,
}

/// Read and select the listed rows: the per-row join state in listed order
/// (finished rows already filled in from the roster) plus the fenced live
/// targets still to be awaited.
fn join_selection(db: &Db, ids: &[i64]) -> Result<(Vec<JoinRow>, Vec<FencedWaitTarget>)> {
    let mut roster = Vec::new();
    for &id in ids {
        if !roster.iter().any(|r: &AgentDispatch| r.id == id) {
            roster.extend(db.get_dispatch(id)?);
        }
    }
    let selected = pipeline_run::wait_all_candidates(&roster, ids)
        .map_err(|error| crate::public_refusal(error.to_string()))?;
    let mut rows = Vec::new();
    let mut live = Vec::new();
    for selected in selected {
        match selected {
            pipeline_run::JoinTarget::Live(target) => {
                live.push(target.clone());
                rows.push(JoinRow {
                    target,
                    exited: false,
                    exit_code: None,
                    gone: false,
                    handoff: None,
                    report: None,
                    artifact: None,
                });
            }
            pipeline_run::JoinTarget::Exited { target, exit_code } => {
                let row = roster.iter().find(|r| r.id == target.id);
                rows.push(JoinRow {
                    exited: true,
                    exit_code,
                    gone: false,
                    handoff: None,
                    report: row.and_then(|r| r.report.clone()),
                    artifact: row.and_then(|r| r.artifact_path.clone()),
                    target,
                });
            }
        }
    }
    Ok((rows, fence_wait_targets(db, live)?))
}

/// Await every live target and fold its answer into `rows`. A target that
/// answers `matched: false` (the timeout) stays `exited: false`; any control
/// failure other than a reaped session is retryable, never a false exit.
async fn wait_join(
    cfg: &Config,
    mut rows: Vec<JoinRow>,
    live: Vec<FencedWaitTarget>,
    timeout: Option<i64>,
    json: bool,
) -> Result<Vec<JoinRow>> {
    if live.is_empty() {
        return Ok(rows);
    }
    let client = match crate::cmd::session::connect(cfg).await {
        Ok(c) => c,
        Err(e) => {
            if json {
                outln!("{}", serde_json::json!({ "error": "no_daemon" }));
            }
            return Err(e);
        }
    };
    let mut set = spawn_exit_waits(client, live, timeout);
    while let Some(joined) = set.join_next().await {
        let (t, outcome) = joined.map_err(|e| anyhow::anyhow!("wait task failed: {e}"))?;
        let (matched, exit_code, gone) = classify_wait_outcome(outcome)
            .map_err(|e| anyhow::Error::new(crate::cmd::Retryable(e)))?;
        if !matched {
            continue;
        }
        // The same wake-time read and fence as the single-row wake.
        let (handoff, report, artifact) = if gone {
            let (handoff, report, artifact) = wake_handoff(Db::open(), &t);
            (Some(handoff), report, artifact)
        } else {
            let (report, artifact) = row_report_artifact(t.target.id)
                .map_err(|e| anyhow::Error::new(crate::cmd::Retryable(e)))?;
            (None, report, artifact)
        };
        if let Some(row) = rows.iter_mut().find(|r| r.target.id == t.target.id) {
            row.exited = true;
            row.exit_code = exit_code;
            row.gone = gone;
            row.handoff = handoff;
            row.report = report;
            row.artifact = artifact;
        }
    }
    Ok(rows)
}

/// The listed rows still running, in listed order.
fn join_running(rows: &[JoinRow]) -> Vec<i64> {
    rows.iter()
        .filter(|r| !r.exited)
        .map(|r| r.target.id)
        .collect()
}

/// The join's JSON answer: `matched` is true only when every row exited,
/// `rows` carries each listed row's exit status and `running` names the rows
/// a timeout left behind.
fn join_json(rows: &[JoinRow]) -> serde_json::Value {
    let running = join_running(rows);
    let listed: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let session = (!r.target.session_id.is_empty()).then_some(&r.target.session_id);
            let mut v = serde_json::json!({
                "row": r.target.id,
                "session": session,
                "stage": r.target.stage,
                "issue": r.target.issue_id,
                "exited": r.exited,
                "exit_code": r.exit_code,
                "report": r.report,
                "artifact": r.artifact,
            });
            if let Some(handoff) = r.handoff {
                v["gone"] = serde_json::json!(r.gone);
                v["handoff_outcome"] = serde_json::json!(handoff);
                v["handoff_present"] = serde_json::json!(handoff.handoff_present());
            }
            v
        })
        .collect();
    serde_json::json!({
        "matched": running.is_empty(),
        "all": true,
        "rows": listed,
        "running": running,
    })
}

/// The join's human answer: one line per listed row (its report underneath),
/// then the rows a timeout left running.
fn join_human(rows: &[JoinRow]) -> Vec<String> {
    let mut lines = Vec::new();
    for r in rows {
        let id = r.target.id;
        let (stage, report) = wait_human_text(
            r.target.stage.as_deref().unwrap_or("-"),
            r.report.as_deref(),
        );
        lines.push(match (r.exited, r.handoff, r.exit_code) {
            (false, _, _) => format!("dispatch {id} ({stage}) still running"),
            (true, Some(handoff), _) => format!(
                "dispatch {id} ({stage}) session is gone: {}",
                handoff_message(handoff)
            ),
            (true, None, Some(code)) => format!("dispatch {id} ({stage}) exited {code}"),
            (true, None, None) => format!("dispatch {id} ({stage}) exited ?"),
        });
        if let Some(text) = report {
            lines.push("report:".to_string());
            lines.push(text);
        }
    }
    let running = join_running(rows);
    if !running.is_empty() {
        let ids: Vec<String> = running.iter().map(i64::to_string).collect();
        lines.push(format!(
            "timeout waiting on dispatch rows still running: {}",
            ids.join(", ")
        ));
    }
    lines
}

fn handoff_message(outcome: pipeline_run::HandoffOutcome) -> &'static str {
    match outcome {
        pipeline_run::HandoffOutcome::VerifiedHandoff => {
            "verified handoff; run dispatch verify before advancing"
        }
        pipeline_run::HandoffOutcome::UnverifiedCandidate => {
            "unverified handoff candidate; verify before retry or reconciliation"
        }
        pipeline_run::HandoffOutcome::Absent => "no verified handoff; safe to retry or reconcile",
        pipeline_run::HandoffOutcome::InfrastructureUnknown => {
            "handoff verification unavailable; retry verification before deciding"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::NotificationStore;
    use thegn_core::util::{git_ok, git_out_allow_empty};

    #[test]
    fn report_head_revision_must_be_a_hex_oid() {
        assert!(is_hex_oid(&"a".repeat(40)));
        assert!(is_hex_oid(&"f".repeat(64)));
        assert!(!is_hex_oid("HEAD"));
        assert!(!is_hex_oid(&format!("{}g", "a".repeat(39))));
        assert!(!is_hex_oid(&format!("-{}", "a".repeat(40))));
    }

    #[test]
    fn stage_artifact_override_is_refused_for_staged_rows() {
        for artifact in ["README.md", ""] {
            let err = refuse_stage_artifact_override(Some("code"), Some(artifact))
                .unwrap_err()
                .to_string();
            assert!(err.contains("--artifact is not accepted"), "{err}");
            assert!(err.contains("code"), "{err}");
        }
    }

    #[test]
    fn stage_artifact_override_allows_plain_rows_and_omitted_artifact() {
        assert!(refuse_stage_artifact_override(None, Some("notes.md")).is_ok());
        assert!(refuse_stage_artifact_override(Some("code"), None).is_ok());
        assert!(refuse_stage_artifact_override(None, None).is_ok());
    }

    fn db(name: &str) -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join(format!("{name}.db"))).unwrap();
        (dir, db)
    }

    #[test]
    fn set_status_refuses_resurrecting_a_done_row() {
        let (_dir, db) = db("set-status-terminal");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-242", "/wt/done", "claude"))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Done)
            .unwrap();

        let err = set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Running,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("done to running"));
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn set_status_json_error_kind_classifies_typed_refusals() {
        use thegn_core::db::DispatchTransitionConflict as Conflict;

        let illegal = anyhow::Error::new(Conflict::Illegal {
            id: 7,
            from: AgentDispatchStatus::Running,
            to: AgentDispatchStatus::Merged,
        });
        let stale = anyhow::Error::new(Conflict::Stale {
            id: 7,
            expected: AgentDispatchStatus::Running,
            actual: AgentDispatchStatus::Done,
        });
        let evidence = anyhow::Error::new(DoneGateRefused {
            id: 7,
            reasons: vec!["missing artifact".into()],
            evidence: vec![pipeline_run::VerifyRefusal::Absent],
        });
        let missing = anyhow::Error::new(thegn_core::db::MissingDispatch { id: 7 });
        let plain = anyhow::anyhow!("unclassified");

        assert_eq!(set_status_error_kind(&illegal), Some("illegal_transition"));
        assert_eq!(set_status_error_kind(&stale), Some("stale"));
        assert_eq!(set_status_error_kind(&evidence), Some("missing_evidence"));
        assert_eq!(set_status_error_kind(&missing), Some("missing_row"));
        assert_eq!(set_status_error_kind(&plain), None);
    }

    #[test]
    fn done_refusal_public_message_omits_artifact_paths() {
        let refusal = DoneGateRefused {
            id: 42,
            reasons: vec![
                "artifact \"/home/foreign-user/private/secret.md\" exists but is not committed and clean in HEAD".into(),
            ],
            evidence: vec![pipeline_run::VerifyRefusal::Uncommitted],
        };
        let message = done_refusal_public_message(&refusal);
        assert!(message.contains("not verifiably finished"));
        assert!(message.contains("not committed"));
        assert!(!message.contains("foreign-user"));
        assert!(!message.contains("secret.md"));
    }

    #[test]
    fn done_refusal_public_message_keeps_evidence_specific_remedies() {
        let unpublished = DoneGateRefused {
            id: 17,
            reasons: vec!["arbitrary artifact path says not committed".into()],
            evidence: vec![pipeline_run::VerifyRefusal::UnpublishedReservation],
        };
        let absent = DoneGateRefused {
            id: 18,
            reasons: vec!["/private/not committed/secret.md does not exist".into()],
            evidence: vec![pipeline_run::VerifyRefusal::Absent],
        };
        let unpublished_message = done_refusal_public_message(&unpublished);
        let absent_message = done_refusal_public_message(&absent);
        assert!(unpublished_message.contains("wait for publication"));
        assert!(!unpublished_message.contains("commit it"));
        assert!(absent_message.contains("does not exist"));
        assert!(!absent_message.contains("commit it"));
        assert!(!absent_message.contains("secret.md"));
        let public_absent = crate::public_refusal(absent_message);
        assert!(!crate::user_error_message(&public_absent).contains("commit it"));
        let public_unpublished = crate::public_refusal(unpublished_message);
        assert!(crate::user_error_message(&public_unpublished).contains("wait for publication"));
    }

    #[test]
    fn scope_refusal_public_message_keeps_safe_chunk_name_and_row_id() {
        let safe = scope_refusal_public_message(
            "chunk scope gate refused src/chunk.rs:\n  - a.rs vs b: a.rs collides with b.rs (active row 42)",
        );
        assert!(safe.contains("src/chunk.rs"));
        assert!(safe.contains("row 42"));
        let hostile = scope_refusal_public_message(
            "chunk scope gate refused /home/foreign-user/private.rs:\n  - x vs y: /private/secret.rs collides (active row 43)",
        );
        assert!(!hostile.contains("foreign-user"));
        assert!(!hostile.contains("secret.rs"));
        assert!(hostile.contains("row 43"));
        let rendered = crate::user_error_message(&crate::public_refusal(hostile));
        assert!(!rendered.contains("foreign-user"));
        assert!(!rendered.contains("secret.rs"));
        assert!(rendered.contains("row 43"));
    }

    #[test]
    fn set_status_json_classifies_queued_to_done_as_illegal_transition() {
        let (_dir, db) = db("set-status-json-queued");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-977", "/wt/queued", "claude"))
            .unwrap();
        let error = set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap_err();
        assert_eq!(set_status_error_kind(&error), Some("illegal_transition"));
        assert!(error.to_string().contains("queued to done"));
    }

    #[test]
    fn set_status_json_classifies_missing_artifact_as_missing_evidence() {
        let (_dir, db) = db("set-status-json-evidence");
        let id = db
            .put_agent_dispatch(NewDispatch {
                artifact_path: Some("missing-handoff.md"),
                ..NewDispatch::new("linear:THE-977", "/wt/missing", "claude")
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let error = set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap_err();
        assert_eq!(set_status_error_kind(&error), Some("missing_evidence"));
        assert!(error.to_string().contains("not verifiably finished"));
    }

    #[test]
    fn set_status_reports_illegal_transition_before_done_artifact_gate() {
        let (_dir, db) = db("set-status-illegal-before-gate");
        let id = db
            .put_agent_dispatch(NewDispatch {
                artifact_path: Some("missing-handoff.md"),
                ..NewDispatch::new("linear:THE-242", "/wt/merged", "claude")
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Merged)
            .unwrap();

        let err = set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<thegn_core::db::DispatchTransitionConflict>(),
            Some(thegn_core::db::DispatchTransitionConflict::Illegal {
                from: AgentDispatchStatus::Merged,
                to: AgentDispatchStatus::Done,
                ..
            })
        ));
    }

    #[test]
    fn set_status_door_matches_the_transition_table_for_every_pair() {
        use AgentDispatchStatus as St;
        use thegn_core::db::DispatchTransitionConflict as Conflict;

        let (dir, db) = db("set-status-door-matrix");
        let stored = [
            St::Queued,
            St::Spawning,
            St::Running,
            St::WaitingHuman,
            St::PrOpen,
            St::Merged,
            St::Abandoned,
            St::Done,
            St::Failed,
            St::Unknown,
        ];
        let mut allowed_count: usize = 0;
        let mut refused_count: usize = 0;

        for (index, from) in stored.iter().copied().enumerate() {
            for (pair, to) in stored.iter().copied().enumerate() {
                let label = format!("{from:?} -> {to:?}");
                let id = db
                    .put_agent_dispatch(NewDispatch::new(
                        &format!("linear:CLIDOOR-{index}-{pair}"),
                        &format!("/wt/clidoor-{index}-{pair}"),
                        "claude",
                    ))
                    .unwrap();
                if from == St::Unknown {
                    rusqlite::Connection::open(dir.path().join("set-status-door-matrix.db"))
                        .unwrap()
                        .execute(
                            "UPDATE agent_dispatches SET status='zombie' WHERE id=?1",
                            rusqlite::params![id],
                        )
                        .unwrap();
                } else {
                    db.update_dispatch_status(id, from).unwrap();
                    if from == St::Spawning {
                        assert!(db.bind_dispatch_session(id, "matrix-session").unwrap());
                    }
                }
                assert_eq!(
                    db.get_dispatch(id).unwrap().unwrap().status,
                    from,
                    "{label}: fixture must store the requested source status"
                );

                let result = set_status_on_led(&db, id, to, false, None, LeadProof::Unbound, true);
                let allowed = thegn_core::db::set_status_transition_allowed(from, to);
                if allowed {
                    allowed_count += 1;
                    assert!(result.is_ok(), "{label}: allowed transition was refused");
                    assert_eq!(
                        db.get_dispatch(id).unwrap().unwrap().status,
                        to,
                        "{label}: allowed transition must update the row"
                    );
                } else {
                    refused_count += 1;
                    assert!(result.is_err(), "{label}: refused transition was accepted");
                    let error = result.unwrap_err();
                    assert_eq!(
                        set_status_error_kind(&error),
                        Some("illegal_transition"),
                        "{label}: refused transition must classify as illegal"
                    );
                    let conflict = error.downcast_ref::<Conflict>().unwrap_or_else(|| {
                        panic!("{label}: refusal did not retain its typed transition conflict")
                    });
                    match conflict {
                        Conflict::Illegal {
                            id: got_id,
                            from: got_from,
                            to: got_to,
                        } => {
                            assert_eq!(*got_id, id, "{label}: conflict row id differs");
                            assert_eq!(*got_from, from, "{label}: conflict source differs");
                            assert_eq!(*got_to, to, "{label}: conflict target differs");
                        }
                        Conflict::Stale { .. } => {
                            panic!("{label}: expected Illegal conflict, got Stale")
                        }
                    }
                    assert_eq!(
                        db.get_dispatch(id).unwrap().unwrap().status,
                        from,
                        "{label}: refused transition must leave the row unchanged"
                    );
                    if from == St::Unknown {
                        let raw_status = rusqlite::Connection::open(
                            dir.path().join("set-status-door-matrix.db"),
                        )
                        .unwrap()
                        .query_row(
                            "SELECT status FROM agent_dispatches WHERE id=?1",
                            [id],
                            |row| row.get::<_, String>(0),
                        )
                        .unwrap();
                        assert_eq!(
                            raw_status, "zombie",
                            "{label}: refused transition must preserve the legacy value"
                        );
                    }
                }
            }
        }

        assert_eq!(
            allowed_count + refused_count,
            100,
            "matrix must cover 10 x 10 pairs"
        );
        assert!(allowed_count > 0, "matrix must include allowed transitions");
        assert!(
            allowed_count < 100,
            "matrix must include refused transitions"
        );

        let exercise = |from: St, to: St, key: &str| {
            let id = db
                .put_agent_dispatch(NewDispatch::new(
                    &format!("linear:CLIDOOR-PIN-{key}"),
                    &format!("/wt/clidoor-pin-{key}"),
                    "claude",
                ))
                .unwrap();
            if from == St::Unknown {
                rusqlite::Connection::open(dir.path().join("set-status-door-matrix.db"))
                    .unwrap()
                    .execute(
                        "UPDATE agent_dispatches SET status='zombie' WHERE id=?1",
                        rusqlite::params![id],
                    )
                    .unwrap();
            } else {
                db.update_dispatch_status(id, from).unwrap();
            }
            let result = set_status_on_led(&db, id, to, false, None, LeadProof::Unbound, true);
            (id, result)
        };

        let (id, result) = exercise(St::Done, St::Running, "done-running");
        let error = result.unwrap_err();
        assert_eq!(
            set_status_error_kind(&error),
            Some("illegal_transition"),
            "Done -> Running must refuse resurrection"
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            St::Done,
            "Done -> Running must preserve the row"
        );

        let (_id, result) = exercise(St::Merged, St::Done, "merged-done");
        assert_eq!(
            set_status_error_kind(&result.unwrap_err()),
            Some("illegal_transition"),
            "Merged -> Done must be refused"
        );

        let (id, result) = exercise(St::Failed, St::Done, "failed-done");
        assert!(
            result.is_ok(),
            "Failed -> Done must be accepted for a plain row"
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            St::Done,
            "Failed -> Done must update the row"
        );

        let (id, result) = exercise(St::Unknown, St::Failed, "unknown-failed");
        assert!(result.is_ok(), "Unknown -> Failed must be accepted");
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            St::Failed,
            "Unknown -> Failed must update the row"
        );

        let (id, result) = exercise(St::Running, St::Unknown, "running-unknown");
        assert_eq!(
            set_status_error_kind(&result.unwrap_err()),
            Some("illegal_transition"),
            "Running -> Unknown must be refused"
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            St::Running,
            "Running -> Unknown must preserve the row"
        );
    }

    #[test]
    fn forced_status_requires_done_and_a_nonblank_reason_before_writing() {
        let (_dir, db) = db("set-status-force-reason-required");
        let id = db
            .put_agent_dispatch(NewDispatch::new(
                "linear:THE-270",
                "/wt/force-required",
                "claude",
            ))
            .unwrap();
        for why in [None, Some("  ")] {
            assert!(
                set_status_on_led(
                    &db,
                    id,
                    AgentDispatchStatus::Done,
                    true,
                    why,
                    LeadProof::Unbound,
                    true,
                )
                .is_err()
            );
            assert_eq!(
                db.get_dispatch(id).unwrap().unwrap().status,
                AgentDispatchStatus::Queued
            );
            assert!(db.dispatch_override(id).unwrap().is_none());
            assert_eq!(db.dispatch_note_count(id, None).unwrap(), 0);
        }
        assert!(
            set_status_on_led(
                &db,
                id,
                AgentDispatchStatus::Running,
                true,
                Some("x"),
                LeadProof::Unbound,
                true,
            )
            .is_err()
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Queued
        );
        assert!(db.dispatch_override(id).unwrap().is_none());
    }

    #[test]
    fn forced_status_writes_reasoned_done_and_json_annotation_is_stable() {
        let (_dir, db) = db("set-status-force-reason-write");
        let id = db
            .put_agent_dispatch(NewDispatch::new(
                "linear:THE-270-W",
                "/wt/force-write",
                "claude",
            ))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            true,
            Some("reviewed"),
            LeadProof::Unbound,
            true,
        )
        .unwrap();
        let record = db.dispatch_override(id).unwrap().unwrap();
        assert_eq!(record.reason, "reviewed");
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );

        let mut value = serde_json::json!({"id": id});
        annotate_override(&mut value, Some(&record));
        assert_eq!(value["forced"], true);
        assert_eq!(value["force_reason"], "reviewed");
        assert_eq!(value["forced_at_ms"], record.at_ms);
        assert_eq!(
            status_with_override("done".into(), Some(&record)),
            "done(forced)"
        );
        assert!(note_with_override("-", Some(&record)).contains("forced: reviewed"));
        let mut ordinary = serde_json::json!({"id": 2});
        annotate_override(&mut ordinary, None);
        assert!(ordinary.get("forced").is_none());
        assert_eq!(status_with_override("queued".into(), None), "queued");
    }

    #[test]
    fn assigned_but_missing_artifact_is_not_a_gone_wake_handoff() {
        let (_dir, db) = db("wake-missing-artifact");
        let (_worktree_dir, worktree) = git_repo("wake-worktree");
        let id = db
            .put_dispatch_with_parent_check(thegn_core::issue::NewDispatch {
                stage: Some("code"),
                artifact_path: None,
                ..thegn_core::issue::NewDispatch::new(
                    "linear:THE-253",
                    worktree.to_str().unwrap(),
                    "coder",
                )
            })
            .unwrap();
        db.bind_dispatch_session(id, "session-253").unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        let target = FencedWaitTarget {
            target: WaitTarget {
                id,
                session_id: run.session_id,
                stage: Some("code".into()),
                issue_id: "linear:THE-253".into(),
            },
            run_gen: run.run_gen,
        };
        let (outcome, _, artifact) = wake_handoff(Ok(db), &target);
        let expected = pipeline_run::artifact_path("linear:THE-253", "code", id);
        assert_eq!(artifact.as_deref(), Some(expected.as_str()));
        assert_eq!(outcome, pipeline_run::HandoffOutcome::Absent);
        assert!(!outcome.handoff_present(), "assigned path is not a handoff");
    }

    #[test]
    fn artifactless_pipeline_reservation_is_not_a_verified_wake_handoff() {
        let (_dir, db) = db("wake-reservation");
        let (_worktree_dir, worktree) = git_repo("wake-reservation-worktree");
        let id = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch {
                stage: Some("code"),
                ..thegn_core::issue::NewDispatch::new(
                    "linear:THE-241",
                    worktree.to_str().unwrap(),
                    "coder",
                )
            })
            .unwrap();
        db.set_dispatch_report(id, "verdict: done").unwrap();
        db.bind_dispatch_session(id, "reservation-session").unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        let target = FencedWaitTarget {
            target: WaitTarget {
                id,
                session_id: run.session_id,
                stage: Some("code".into()),
                issue_id: "linear:THE-241".into(),
            },
            run_gen: run.run_gen,
        };
        let (outcome, _, artifact) = wake_handoff(Ok(db), &target);
        // The reservation records the artifact path it expects (THE-241), but
        // no artifact was ever written there, so it is still not a verified handoff.
        assert_eq!(
            artifact.as_deref(),
            Some(pipeline_run::artifact_path("linear:THE-241", "code", id).as_str())
        );
        assert_eq!(outcome, pipeline_run::HandoffOutcome::UnverifiedCandidate);
    }

    #[test]
    fn changed_session_while_selecting_wait_is_retryable() {
        let (_dir, db) = db("wait-session-fence");
        let (_worktree_dir, worktree) = git_repo("wait-session-worktree");
        let id = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch::new(
                "linear:THE-253",
                worktree.to_str().unwrap(),
                "coder",
            ))
            .unwrap();
        db.bind_dispatch_session(id, "current-session").unwrap();
        let error = fence_wait_targets(
            &db,
            vec![WaitTarget {
                id,
                session_id: "selected-session".into(),
                stage: Some("code".into()),
                issue_id: "linear:THE-253".into(),
            }],
        )
        .unwrap_err();
        assert!(error.downcast_ref::<crate::cmd::Retryable>().is_some());
        assert!(error.to_string().contains("changed session"));
    }

    #[test]
    fn committed_artifact_and_report_are_verified_for_the_selected_run() {
        let (_dir, db) = db("wake-verified-artifact");
        let (_worktree_dir, worktree) = git_repo("wake-verified-worktree");
        let id = db
            .put_dispatch_with_parent_check(thegn_core::issue::NewDispatch {
                stage: Some("code"),
                artifact_path: None,
                ..thegn_core::issue::NewDispatch::new(
                    "linear:THE-253",
                    worktree.to_str().unwrap(),
                    "coder",
                )
            })
            .unwrap();
        let artifact = pipeline_run::artifact_path("linear:THE-253", "code", id);
        let artifact_path = worktree.join(&artifact);
        std::fs::create_dir_all(artifact_path.parent().unwrap()).unwrap();
        std::fs::write(&artifact_path, "# finished\n").unwrap();
        assert!(git_ok(&worktree, &["add", "--", artifact.as_str()]));
        assert!(git_ok(&worktree, &["commit", "-q", "-m", "handoff"]));
        db.bind_dispatch_session(id, "session-253").unwrap();
        write_report(
            &db,
            id,
            "PASS\ngate: cargo nextest run --workspace -- 1 passed, 0 skipped",
            false,
        )
        .unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        let mut target = FencedWaitTarget {
            target: WaitTarget {
                id,
                session_id: run.session_id,
                stage: Some("code".into()),
                issue_id: "linear:THE-253".into(),
            },
            run_gen: run.run_gen,
        };
        let (outcome, _, _) = wake_handoff(Ok(db), &target);
        assert_eq!(outcome, pipeline_run::HandoffOutcome::VerifiedHandoff);
        assert!(outcome.handoff_present());
        target.run_gen += 1;
        let (stale, _, _) = wake_handoff(
            Db::open_at(&_dir.path().join("wake-verified-artifact.db")),
            &target,
        );
        assert_eq!(stale, pipeline_run::HandoffOutcome::InfrastructureUnknown);
    }

    fn report_fence_fixture(name: &str) -> (tempfile::TempDir, Db, tempfile::TempDir, i64) {
        let (dir, db) = db(name);
        let (worktree_dir, worktree) = git_repo(&format!("{name}-wt"));
        let id = db
            .put_dispatch_with_parent_check(thegn_core::issue::NewDispatch {
                stage: Some("code"),
                artifact_path: None,
                ..thegn_core::issue::NewDispatch::new(
                    "linear:THE-253",
                    worktree.to_str().unwrap(),
                    "coder",
                )
            })
            .unwrap();
        (dir, db, worktree_dir, id)
    }

    #[test]
    fn report_fence_record_report_loses_to_a_republish() {
        let (_dir, db, _worktree_dir, id) = report_fence_fixture("report-fence");
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        let error = record_report_with(
            &db,
            &run,
            "PASS\ngate: cargo nextest run --workspace -- 1 passed, 0 skipped",
            &mut || {
                assert!(db.bind_dispatch_session(id, "sess-republished").unwrap());
            },
        )
        .err()
        .expect("the republished run must refuse the old run's report");
        assert!(
            error
                .downcast_ref::<thegn_core::db::ReportRunChanged>()
                .is_some(),
            "{error}"
        );
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().report, None);
    }

    #[test]
    fn report_fence_for_run_refuses_a_run_republished_after_verification() {
        let (_dir, db, _worktree_dir, id) = report_fence_fixture("report-fence-for-run");
        // The run the capability token was minted for (not yet bound).
        let observed = db.dispatch_run_ref(id).unwrap().unwrap();
        // Republished by another process after verification, before the write.
        assert!(db.bind_dispatch_session(id, "sess-b").unwrap());
        let error = record_report_for_run(
            &db,
            &observed,
            "PASS\ngate: cargo nextest run --workspace -- 1 passed, 0 skipped",
        )
        .err()
        .expect("the old run's report must be refused");
        assert!(
            error
                .downcast_ref::<thegn_core::db::ReportRunChanged>()
                .is_some(),
            "{error}"
        );
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().report, None);
    }

    #[test]
    fn report_fence_record_report_without_a_race_still_files() {
        let (_dir, db, _worktree_dir, id) = report_fence_fixture("report-fence-ok");
        let text = "PASS\ngate: cargo nextest run --workspace -- 1 passed, 0 skipped";
        record_report(&db, id, text).unwrap();
        assert!(db.get_dispatch(id).unwrap().unwrap().report.is_some());
    }

    #[test]
    fn a_report_bound_to_a_newer_commit_is_not_a_verified_wake_handoff() {
        let (_dir, db) = db("wake-stale-report-commit");
        let (_worktree_dir, worktree) = git_repo("wake-stale-report-worktree");
        let id = db
            .put_dispatch_with_parent_check(thegn_core::issue::NewDispatch {
                stage: Some("code"),
                artifact_path: None,
                ..thegn_core::issue::NewDispatch::new(
                    "linear:THE-253",
                    worktree.to_str().unwrap(),
                    "coder",
                )
            })
            .unwrap();
        let artifact = pipeline_run::artifact_path("linear:THE-253", "code", id);
        let artifact_path = worktree.join(&artifact);
        std::fs::create_dir_all(artifact_path.parent().unwrap()).unwrap();
        std::fs::write(&artifact_path, "version one\n").unwrap();
        assert!(git_ok(&worktree, &["add", "--", artifact.as_str()]));
        assert!(git_ok(&worktree, &["commit", "-q", "-m", "artifact one"]));
        let first =
            thegn_core::util::git_out_allow_empty(&worktree, &["rev-parse", "HEAD"]).unwrap();
        std::fs::write(&artifact_path, "version two\n").unwrap();
        assert!(git_ok(&worktree, &["add", "--", artifact.as_str()]));
        assert!(git_ok(&worktree, &["commit", "-q", "-m", "artifact two"]));
        db.bind_dispatch_session(id, "session-stale-report")
            .unwrap();
        write_report(
            &db,
            id,
            "PASS\ngate: cargo nextest run --workspace -- 1 passed, 0 skipped",
            false,
        )
        .unwrap();
        assert!(git_ok(&worktree, &["reset", "-q", "--hard", &first]));
        let row = db.get_dispatch(id).unwrap().unwrap();
        let done_error = done_gate_bound(&db, &row).unwrap_err().to_string();
        assert!(
            done_error.contains("older or changed artifact commit"),
            "{done_error}"
        );
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        let target = FencedWaitTarget {
            target: WaitTarget {
                id,
                session_id: run.session_id,
                stage: Some("code".into()),
                issue_id: "linear:THE-253".into(),
            },
            run_gen: run.run_gen,
        };
        let (outcome, _, _) = wake_handoff(Ok(db), &target);
        assert_eq!(outcome, pipeline_run::HandoffOutcome::UnverifiedCandidate);
        assert!(!outcome.handoff_present());
    }

    #[test]
    fn failed_status_observation_is_unknown_not_clean() {
        assert_eq!(
            worktree_state_from_status(None),
            pipeline_run::WorktreeState::Unknown
        );
        assert_eq!(
            worktree_state_from_status(Some("")),
            pipeline_run::WorktreeState::Clean
        );
    }

    #[test]
    fn a_bad_outcome_prompts_for_a_reason_but_is_never_blocked() {
        use thegn_core::issue::AgentDispatchStatus as S;
        // The case that made 40 of 45 bad rows unreadable: closed as failed
        // with nothing at all recording why.
        assert!(wants_a_reason(S::Failed, false, false, false));
        assert!(wants_a_reason(S::Abandoned, false, false, false));
        // Any one source of explanation is enough — the point is that SOMETHING
        // says why, not that it came from this flag.
        assert!(
            !wants_a_reason(S::Failed, true, false, false),
            "--why given"
        );
        assert!(
            !wants_a_reason(S::Failed, false, true, false),
            "the worker's own report explains it"
        );
        assert!(
            !wants_a_reason(S::Failed, false, false, true),
            "a prior note (e.g. the reaper's) explains it"
        );
        // A good outcome is not interrogated, and `done` has its own gate.
        assert!(!wants_a_reason(S::Done, false, false, false));
        assert!(!wants_a_reason(S::Merged, false, false, false));
        assert!(!wants_a_reason(S::WaitingHuman, false, false, false));
    }

    #[test]
    fn the_note_column_is_one_line_and_truncated() {
        assert_eq!(note_cell(None), "-");
        assert_eq!(
            note_cell(Some("limit: weekly limit")),
            "limit: weekly limit"
        );
        // A multi-line note (an attempt line with a relaunch failure under it)
        // collapses to one line; a long one truncates with an ellipsis.
        let two_lines = "transport: connection error. (attempt 3/3)\nrelaunch failed: no harness";
        assert_eq!(
            note_cell(Some(two_lines)),
            "transport: connection error. (at…"
        );
    }

    #[test]
    fn note_quota_status_json_reports_total_shown_truncated_and_quota() {
        let (_dir, db) = db("note-quota-status");
        let row = put(
            &db,
            NewDispatch::new("linear:THE-243-status", "/wt/note-status", "claude"),
        )
        .unwrap();
        for _ in 0..25 {
            db.append_dispatch_note_record(row.id, "progress").unwrap();
        }
        let total = db.dispatch_note_count(row.id, None).unwrap();
        let page = db.newest_dispatch_notes(row.id, None, 20).unwrap();
        let mut value = serde_json::json!({
            "notes": page.iter().map(|note| note.text.as_str()).collect::<Vec<_>>()
        });
        attach_note_quota_status(&mut value, total, page.len());
        assert_eq!(value["notes_total"], 25);
        assert_eq!(value["notes_shown"], 20);
        assert!(value["truncated"].as_bool().unwrap());
        assert_eq!(
            value["quota"]["max_notes"],
            pipeline_report::NOTE_MAX_PER_ROW
        );
        assert_eq!(
            value["quota"]["max_bytes"],
            pipeline_report::NOTE_MAX_BYTES_PER_ROW
        );
    }

    #[test]
    fn note_quota_write_note_json_error_names_the_kind() {
        let quota = DispatchNoteQuotaExceeded {
            dispatch_id: 42,
            kind: NoteQuotaKind::Count,
            notes: pipeline_report::NOTE_MAX_PER_ROW,
            bytes: 2_000,
            retry_after_ms: 0,
        };
        let value = note_quota_error_json(42, &quota);
        assert_eq!(value["id"], 42);
        assert_eq!(value["error"], "note_quota_exceeded");
        assert_eq!(value["kind"], "count");
        assert_eq!(value["notes"], 2_000);
        assert_eq!(value["bytes"], 2_000);
        let byte_quota = DispatchNoteQuotaExceeded {
            kind: NoteQuotaKind::Bytes,
            ..quota
        };
        assert_eq!(note_quota_error_json(42, &byte_quota)["kind"], "bytes");
        let rate_quota = DispatchNoteQuotaExceeded {
            kind: NoteQuotaKind::Rate,
            retry_after_ms: 1_500,
            ..quota
        };
        let rate = note_quota_error_json(42, &rate_quota);
        assert_eq!(rate["kind"], "rate");
        assert_eq!(rate["retry_after_ms"], 1_500);
    }

    #[test]
    fn dispatch_display_cells_replace_terminal_and_bidi_controls() {
        let hostile = "issue\x1b[2J\u{202e}\u{0085}";
        let (issue, stage, note) = display_dispatch_cells(
            hostile,
            "stage\x1b[2J\u{202e}\u{0085}",
            Some("note\x1b[2J\u{202e}\u{0085}"),
        );
        for value in [&issue, &stage, &note] {
            assert!(
                value
                    .chars()
                    .all(|c| !c.is_control() && !pipeline_report::is_format_control(c)),
                "unsafe display value: {value:?}"
            );
        }
    }

    #[test]
    fn status_multiline_display_sanitizes_each_legacy_line() {
        let shown = display_multiline("report\x1b[2J\n\u{202e}verdict\u{0085}");
        assert_eq!(shown.lines().count(), 2);
        assert!(shown.lines().all(|line| {
            line.chars()
                .all(|c| !c.is_control() && !pipeline_report::is_format_control(c))
        }));
    }

    #[test]
    fn wait_human_output_sanitizes_stage_and_report() {
        let (stage, report) = wait_human_text(
            "build\x1b]0;x\x07",
            Some("PASS\x1b[2J\n\u{202e}gate\u{0085}"),
        );
        let report = report.unwrap();
        assert_eq!(report.lines().count(), 2);
        assert!(
            std::iter::once(stage.as_str())
                .chain(report.lines())
                .all(|line| {
                    line.chars()
                        .all(|c| !c.is_control() && !pipeline_report::is_format_control(c))
                })
        );
    }

    #[test]
    fn reap_human_output_sanitizes_why() {
        let why = reap_human_why("why\x1b]0;x\x07\u{202e}\u{0085}");
        assert!(
            why.chars()
                .all(|c| !c.is_control() && !pipeline_report::is_format_control(c))
        );
    }

    #[test]
    fn verify_human_output_sanitizes_artifact_warnings_and_reasons() {
        let (artifact, warnings, reasons) = verify_human_text(
            Some("artifact\x1b]0;x\x07"),
            &["warning\u{202e}\u{0085}".into()],
            &["reason\x1b[2J".into()],
        );
        for value in std::iter::once(&artifact)
            .chain(warnings.iter())
            .chain(reasons.iter())
        {
            assert!(
                value
                    .chars()
                    .all(|c| !c.is_control() && !pipeline_report::is_format_control(c))
            );
        }
    }

    #[test]
    fn lease_cli_classifies_missing_expired_replaced_and_live_outcomes() {
        let now = 10_000;
        assert_eq!(lease_show_outcome(None, now), "free");
        assert_eq!(
            lease_show_outcome(Some(&("owner".into(), now)), now),
            "expired"
        );
        assert_eq!(
            lease_show_outcome(Some(&("owner".into(), now + 1)), now),
            "live"
        );
        assert_eq!(
            lease_show_owners(Some(&("owner".into(), now + 1)), now),
            (Some("owner"), None)
        );
        assert_eq!(
            lease_show_owners(Some(&("owner".into(), now)), now),
            (None, Some("owner"))
        );
        assert_eq!(lease_release_outcome("owner", None, now), "missing");
        assert_eq!(
            lease_release_outcome("owner", Some(&("other".into(), now + 1)), now),
            "replaced"
        );
        assert_eq!(
            lease_release_outcome("owner", Some(&("owner".into(), now)), now),
            "expired"
        );
        assert_eq!(
            lease_release_outcome("owner", Some(&("owner".into(), now + 1)), now),
            "released"
        );
        assert_eq!(
            lease_renewal_outcome("owner", Err(None), now),
            ("missing", None)
        );
        assert_eq!(
            lease_renewal_outcome("owner", Err(Some(("owner".into(), now))), now),
            ("expired", Some("owner".into()))
        );
        assert_eq!(
            lease_renewal_outcome("owner", Err(Some(("other".into(), now + 1))), now),
            ("replaced", Some("other".into()))
        );
        assert_eq!(
            lease_renewal_outcome("owner", Ok(now + 1), now),
            ("renewed", None)
        );
    }

    #[test]
    fn status_display_keeps_only_the_newest_twenty_notes() {
        let notes: Vec<DispatchNote> = (0..21)
            .map(|id| DispatchNote {
                id,
                dispatch_id: 7,
                created_at_ms: id,
                text: format!("note-{id}"),
            })
            .collect();
        let shown = newest_status_notes(&notes);
        assert_eq!(shown.len(), 20);
        assert_eq!(shown.first().map(|n| n.id), Some(1));
        assert_eq!(shown.last().map(|n| n.id), Some(20));
        assert_eq!(notes.len(), 21);
    }

    /// The shared note load feeds both display modes: roster mode materializes
    /// one note per row, row mode keeps the newest 20, and the digest carries
    /// the full matching count and latest note from the same fetch.
    #[test]
    fn status_note_loading_matches_roster_row_and_digest_contract() {
        assert_eq!(status_note_fetch_limit(true), 20);
        assert_eq!(status_note_fetch_limit(false), 1);

        let (_d, db) = db("status-note-limit");
        let long = put(&db, NewDispatch::new("linear:A", "/wt/a", "claude")).unwrap();
        for i in 0..25 {
            write_note(&db, long.id, &format!("note-{i:02}"), false).unwrap();
        }
        let short = put(&db, NewDispatch::new("linear:B", "/wt/b", "claude")).unwrap();
        for text in ["first", "second", "third"] {
            write_note(&db, short.id, text, false).unwrap();
        }
        let rows = vec![
            db.get_dispatch(long.id).unwrap().unwrap(),
            db.get_dispatch(short.id).unwrap().unwrap(),
        ];

        let (roster_notes, roster_counts) =
            load_status_notes(&db, &rows, None, false).unwrap();
        assert_eq!(roster_notes[&long.id].len(), 1);
        assert_eq!(roster_notes[&long.id][0].text, "note-24");
        assert_eq!(roster_notes[&short.id].len(), 1);
        assert_eq!(roster_notes[&short.id][0].text, "third");
        assert_eq!(roster_counts[&long.id], 25);
        assert_eq!(roster_counts[&short.id], 3);

        let mut roster_digests = pipeline_report::digest(&rows, &roster_notes, None);
        for digest in &mut roster_digests {
            digest.note_count = roster_counts.get(&digest.id).copied().unwrap_or_default();
        }
        assert_eq!(roster_digests[0].note_count, 25);
        assert_eq!(
            roster_digests[0]
                .latest_note
                .as_ref()
                .map(|(_, text)| text.as_str()),
            Some("note-24")
        );
        assert_eq!(roster_digests[1].note_count, 3);
        assert_eq!(
            roster_digests[1]
                .latest_note
                .as_ref()
                .map(|(_, text)| text.as_str()),
            Some("third")
        );

        let row_rows = std::slice::from_ref(&rows[0]);
        let (row_notes, row_counts) = load_status_notes(&db, row_rows, None, true).unwrap();
        let page = &row_notes[&long.id];
        assert_eq!(page.len(), 20);
        assert_eq!(page.first().map(|n| n.text.as_str()), Some("note-05"));
        assert_eq!(page.last().map(|n| n.text.as_str()), Some("note-24"));
        assert_eq!(row_counts[&long.id], 25);
        let mut row_digest = pipeline_report::digest(row_rows, &row_notes, None);
        row_digest[0].note_count = row_counts[&long.id];
        assert_eq!(row_digest[0].note_count, 25);
        assert_eq!(
            row_digest[0]
                .latest_note
                .as_ref()
                .map(|(_, text)| text.as_str()),
            Some("note-24")
        );

        read_status(&db, None, None, false, HistoryPage::default(), false).unwrap();
        read_status(
            &db,
            Some(long.id),
            None,
            false,
            HistoryPage::default(),
            false,
        )
        .unwrap();
    }

    #[test]
    fn rowless_wait_requires_a_positive_hard_timeout() {
        assert!(
            validate_wait_timeout(None, true, None)
                .unwrap_err()
                .to_string()
                .contains("requires --timeout")
        );
        assert!(validate_wait_timeout(None, false, Some(0)).is_err());
        assert!(validate_wait_timeout(Some(7), false, None).is_ok());
        assert!(validate_wait_timeout(None, true, Some(600_000)).is_ok());
    }

    #[test]
    fn the_chunk_cell_is_the_basename_or_a_dash() {
        assert_eq!(chunk_cell(None), "-");
        assert_eq!(chunk_cell(Some("   ")), "-");
        assert_eq!(
            chunk_cell(Some(".thegn/pipeline/A-1/code/chunk-2.md")),
            "chunk-2.md"
        );
        // An absolute path shows the same pointer; the scope itself lives in
        // the file and is only in `dispatch list --json`.
        assert_eq!(chunk_cell(Some("/wt/a/chunk-7.md")), "chunk-7.md");
    }

    #[test]
    fn put_records_the_pipeline_columns_and_reads_the_row_back() {
        let (_d, db) = db("put-cols");
        let lead = put(&db, NewDispatch::new("linear:A-1", "/wt/a", "claude")).unwrap();
        assert_eq!(lead.status, AgentDispatchStatus::Queued);
        assert_eq!(lead.stage, None, "a plain dispatch carries no stage");

        let chunk = put(
            &db,
            NewDispatch {
                issue_id: "linear:A-1",
                worktree_path: "/wt/a",
                agent_name: "coder",
                stage: Some("code"),
                parent_id: Some(lead.id),
                session_id: Some("sess-7"),
                artifact_path: Some(".thegn/pipeline/architect/1.md"),
                chunk_path: Some(".thegn/pipeline/A-1/code/chunk-1.md"),
            },
        )
        .unwrap();
        assert_eq!(chunk.stage.as_deref(), Some("code"));
        assert_eq!(chunk.parent_id, Some(lead.id));
        assert_eq!(chunk.session_id.as_deref(), Some("sess-7"));
        assert_eq!(
            chunk.artifact_path.as_deref(),
            Some(".thegn/pipeline/architect/1.md")
        );
        assert_eq!(
            chunk.chunk_path.as_deref(),
            Some(".thegn/pipeline/A-1/code/chunk-1.md")
        );
        // And the roster read carries them (the columns move together).
        let listed = db.list_dispatches().unwrap();
        assert_eq!(listed[0], chunk);
    }

    #[test]
    fn put_rejects_a_parent_that_does_not_exist() {
        let (_d, db) = db("put-parent");
        let mut new = NewDispatch::new("linear:A-1", "/wt/a", "coder");
        new.parent_id = Some(4242);
        let err = put(&db, new).unwrap_err();
        assert!(err.to_string().contains("4242"), "{err}");
        assert!(
            err.downcast_ref::<thegn_core::db::ParentDispatchConflict>()
                .is_some()
        );
        assert!(
            db.list_dispatches().unwrap().is_empty(),
            "a rejected parent must not leave an orphan row"
        );
    }

    #[test]
    fn put_stage_check_refuses_a_later_stage_parent_before_admission() {
        let (_d, db) = db("put-parent-stage");
        let parent = put(
            &db,
            NewDispatch {
                stage: Some("review"),
                ..NewDispatch::new("linear:A-1", "/wt/a", "reviewer")
            },
        )
        .unwrap();
        let order = ["code".to_string(), "review".to_string()];
        let error = check_parent_stage_before_admission(&db, &order, Some(parent.id), Some("code"))
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<thegn_core::db::ParentDispatchConflict>(),
            Some(thegn_core::db::ParentDispatchConflict {
                parent_id,
                reason: thegn_core::db::ParentEdgeReason::WrongStage { .. },
            }) if *parent_id == parent.id
        ));
        assert_eq!(
            error.to_string(),
            format!(
                "parent dispatch {} is from stage review, later than stage code",
                parent.id
            )
        );
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    // --- chunk-scope gate (THE-86) -------------------------------------------

    /// A worktree dir holding the named chunk files (`path, body`), for the
    /// gate tests. No git: the gate touches the roster and plain files only.
    /// The `String` is the worktree path, borrowed by every call below.
    fn chunk_wt(files: &[(&str, &str)]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in files {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
        }
        let wt = dir.path().to_string_lossy().into_owned();
        (dir, wt)
    }

    #[test]
    fn chunk_file_reads_reject_traversal_and_absolute_paths_and_cap_bytes() {
        let (dir, wt) = chunk_wt(&[
            ("scope.md", "---\nfiles: [src/*.rs]\n---\n"),
            ("dir/scope.md", "---\n---\n"),
            ("dir\\scope.md", "---\n---\n"),
        ]);
        let outside = dir.path().join("outside.md");
        std::fs::write(&outside, "---\n---\n").unwrap();
        assert!(
            read_chunk_file(&wt, "./scope.md")
                .unwrap()
                .contains("files:")
        );
        assert!(read_chunk_file(&wt, "../outside.md").is_err());
        assert!(read_chunk_file(&wt, &format!("{wt}/scope.md")).is_err());
        for alias in [
            "dir//scope.md",
            "dir/./scope.md",
            "dir\\scope.md",
            "scope*.md",
            "CON.md",
        ] {
            assert!(read_chunk_file(&wt, alias).is_err(), "accepted {alias}");
        }
        if crate::platform::test_symlink_supported() {
            crate::platform::test_symlink(
                std::path::Path::new("../outside.md"),
                &dir.path().join("link.md"),
            )
            .unwrap();
            crate::platform::test_symlink(std::path::Path::new(".."), &dir.path().join("subdir"))
                .unwrap();
            assert!(read_chunk_file(&wt, "link.md").is_err());
            assert!(read_chunk_file(&wt, "subdir/outside.md").is_err());
        }

        let large = std::path::Path::new(&wt).join("large.md");
        std::fs::write(&large, vec![b'x'; 1024 * 1024 + 1]).unwrap();
        assert!(read_chunk_file(&wt, "large.md").is_err());
        std::fs::write(
            std::path::Path::new(&wt).join("many-lines.md"),
            vec![b'\n'; 8193],
        )
        .unwrap();
        assert!(read_chunk_file(&wt, "many-lines.md").is_err());
    }

    /// One queued (active) sibling row carrying `chunk` in worktree `wt`.
    fn chunk_row(db: &Db, wt: &str, chunk: &str) -> i64 {
        put(
            db,
            NewDispatch {
                chunk_path: Some(chunk),
                ..NewDispatch::new("linear:A-1", wt, "coder")
            },
        )
        .unwrap()
        .id
    }

    /// Queue a chunk through the same prepared-scope admission path as the CLI.
    fn admitted_chunk_row(db: &Db, wt: &str, chunk: &str) -> i64 {
        claim_admitted_with_refresh(
            db,
            NewDispatch {
                chunk_path: Some(chunk),
                ..NewDispatch::new("linear:A-1", wt, "coder")
            },
            3,
            None,
            wt,
            "linear:A-1",
            Some(chunk),
            None,
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn the_gate_refuses_an_overlapping_active_sibling_naming_paths_rows_and_force() {
        let (_d, wt) = chunk_wt(&[
            ("chunk-1.md", "---\nfiles:\n  - lib.rs\n---\n# one\n"),
            ("chunk-2.md", "---\nfiles: [lib.rs]\n---\n# two\n"),
        ]);
        let db = db("gate-overlap").1;
        let sib = chunk_row(&db, &wt, "chunk-1.md");
        let err = chunk_gate(&db, &wt, "linear:A-1", "chunk-2.md", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("chunk scope gate refused chunk-2.md"), "{err}");
        // The refusal names the CONCRETE colliding paths…
        assert!(err.contains("lib.rs collides with lib.rs"), "{err}");
        // …the sibling's chunk name and roster row id…
        assert!(err.contains("chunk-1"), "{err}");
        assert!(err.contains(&format!("active row {sib}")), "{err}");
        // …and the way out.
        assert!(err.contains("--force"), "{err}");
        // A refusal must leave no row behind (the gate runs before the put).
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn a_row_in_another_worktree_or_issue_is_not_a_sibling() {
        let (_d, wt) = chunk_wt(&[("c.md", "---\nfiles: [lib.rs]\n---\n")]);
        let db = db("gate-scope").1;
        // Same chunk file, same issue, DIFFERENT worktree: not a sibling.
        chunk_row(&db, "/wt/elsewhere", "c.md");
        // Same worktree, DIFFERENT issue: not a sibling either.
        put(
            &db,
            NewDispatch {
                issue_id: "linear:B-2",
                chunk_path: Some("c.md"),
                ..NewDispatch::new("linear:B-2", &wt, "coder")
            },
        )
        .unwrap();
        chunk_gate(&db, &wt, "linear:A-1", "c.md", false).unwrap();
    }

    #[test]
    fn after_is_checked_against_the_done_set_and_names_the_row() {
        let (_d, wt) = chunk_wt(&[
            ("chunk-1.md", "---\nfiles: [a.rs]\n---\n"),
            ("chunk-3.md", "---\nfiles: [b.rs]\nafter: [chunk-1]\n---\n"),
        ]);
        let db = db("gate-after").1;
        let sib = chunk_row(&db, &wt, "chunk-1.md");
        let err = chunk_gate(&db, &wt, "linear:A-1", "chunk-3.md", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("after chunk-1 is not done"), "{err}");
        // The refusal names the row holding that chunk and its status.
        assert!(err.contains(&format!("row {sib}: queued")), "{err}");

        // Done flips the after-gate open — the normal pipeline order.
        db.update_dispatch_status(sib, AgentDispatchStatus::Done)
            .unwrap();
        chunk_gate(&db, &wt, "linear:A-1", "chunk-3.md", false).unwrap();
    }

    #[test]
    fn an_unreadable_active_sibling_blocks_admission_with_row_and_path() {
        let (_d, wt) = chunk_wt(&[("c.md", "---\nfiles: [lib.rs]\n---\n")]);
        let db = db("gate-broken-sib").1;
        // The sibling row points at a chunk file that is GONE from its own
        // worktree. The refusal identifies the row and path requiring action.
        let row = chunk_row(&db, &wt, "missing.md");
        let err = chunk_gate(&db, &wt, "linear:A-1", "c.md", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("row {row}")), "{err}");
        assert!(err.contains("missing.md"), "{err}");
    }

    #[test]
    fn force_overrides_a_refusal_and_skips_the_new_file_read() {
        let (_d, wt) = chunk_wt(&[("chunk-1.md", "---\nfiles: [lib.rs]\n---\n")]);
        let db = db("gate-force").1;
        chunk_row(&db, &wt, "chunk-1.md");
        // The same scope refused without --force…
        assert!(chunk_gate(&db, &wt, "linear:A-1", "chunk-1.md", false).is_err());
        // …passes under --force without reading anything: the new chunk file
        // here does not even exist, which without --force is a refusal.
        chunk_gate(&db, &wt, "linear:A-1", "no-such-chunk.md", true).unwrap();

        // Without --force a missing new chunk file names the path and the fix.
        let err = chunk_gate(&db, &wt, "linear:A-1", "no-such-chunk.md", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no-such-chunk.md"), "{err}");
        assert!(err.contains("not readable"), "{err}");

        // And an unparseable one names the offending line.
        std::fs::write(
            std::path::Path::new(&wt).join("chunk-9.md"),
            "---\nfiles: [a.rs\n---\n",
        )
        .unwrap();
        let err = chunk_gate(&db, &wt, "linear:A-1", "chunk-9.md", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a valid scope"), "{err}");
        assert!(err.contains("line 2"), "{err}");
    }

    #[test]
    fn dispatch_claim_with_chunk_cannot_bypass_scope_admission() {
        let (_d, wt) = chunk_wt(&[
            ("chunk-1.md", "---\nfiles: [src/shared.rs]\n---\n"),
            ("chunk-2.md", "---\nfiles: [src/shared.rs]\n---\n"),
        ]);
        let db = db("claim-chunk-scope").1;
        chunk_row(&db, &wt, "chunk-1.md");
        let result = claim_admitted_with_refresh(
            &db,
            NewDispatch {
                issue_id: "linear:A-1",
                worktree_path: &wt,
                agent_name: "coder",
                stage: Some("code"),
                parent_id: None,
                session_id: None,
                artifact_path: Some("second.md"),
                chunk_path: Some("chunk-2.md"),
            },
            3,
            None,
            &wt,
            "linear:A-1",
            Some("chunk-2.md"),
            None,
        )
        .unwrap();
        assert!(
            matches!(
                result,
                Err(thegn_core::db::DispatchAdmissionDecision::ScopeRefused(_))
            ),
            "{result:?}"
        );
        assert_eq!(
            db.list_dispatches().unwrap().len(),
            1,
            "a refusal must not leave a queued row"
        );
    }

    #[test]
    fn prepared_scope_survives_incoming_chunk_file_replacement() {
        let (_d, wt) = chunk_wt(&[("chunk.md", "---\nfiles: [approved.rs]\n---\n")]);
        let db = db("claim-chunk-replacement").1;
        let prepared = prepare_chunk_admission(&db, &wt, "linear:A-1", "chunk.md").unwrap();
        std::fs::write(
            std::path::Path::new(&wt).join("chunk.md"),
            "---\nfiles: [replacement.rs]\n---\n",
        )
        .unwrap();
        let result = db
            .claim_dispatch_admitted(
                NewDispatch {
                    issue_id: "linear:A-1",
                    worktree_path: &wt,
                    agent_name: "coder",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: None,
                    artifact_path: Some("handoff.md"),
                    chunk_path: Some("chunk.md"),
                },
                2,
                None,
                Some(&prepared),
                None,
            )
            .unwrap();
        assert!(
            result.is_ok(),
            "admission must use the already parsed scope facts: {result:?}"
        );
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn active_sibling_narrowing_or_deletion_cannot_change_admitted_scope() {
        let (_dir, wt) = chunk_wt(&[
            ("chunk-1.md", "---\nfiles: [src/**]\n---\n"),
            ("chunk-2.md", "---\nfiles: [src/shared.rs]\n---\n"),
        ]);
        let db = db("claim-chunk-snapshot").1;
        let first = claim_admitted_with_refresh(
            &db,
            NewDispatch {
                issue_id: "linear:THE-214",
                worktree_path: &wt,
                agent_name: "coder",
                stage: Some("code"),
                parent_id: None,
                session_id: None,
                artifact_path: Some("first.md"),
                chunk_path: Some("chunk-1.md"),
            },
            3,
            None,
            &wt,
            "linear:THE-214",
            Some("chunk-1.md"),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            db.dispatch_chunk_scope(first).unwrap(),
            Some(vec!["src/**".into()])
        );

        std::fs::write(
            std::path::Path::new(&wt).join("chunk-1.md"),
            "---\nfiles: [docs/x.md]\n---\n",
        )
        .unwrap();

        let claim_second = || {
            claim_admitted_with_refresh(
                &db,
                NewDispatch {
                    issue_id: "linear:THE-214",
                    worktree_path: &wt,
                    agent_name: "coder",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: None,
                    artifact_path: Some("second.md"),
                    chunk_path: Some("chunk-2.md"),
                },
                3,
                None,
                &wt,
                "linear:THE-214",
                Some("chunk-2.md"),
                None,
            )
            .unwrap()
        };
        let first_refusal = claim_second().unwrap_err();
        let narrowed_reason = format!("{first_refusal:?}");
        assert!(narrowed_reason.contains("chunk scope gate refused"));
        assert!(narrowed_reason.contains("admitted scope snapshot"));
        std::fs::remove_file(std::path::Path::new(&wt).join("chunk-1.md")).unwrap();
        let deleted_refusal = claim_second().unwrap_err();
        let deleted_reason = format!("{deleted_refusal:?}");
        assert!(deleted_reason.contains("chunk scope gate refused"));
        assert!(deleted_reason.contains("admitted scope snapshot"));
        assert!(!deleted_reason.contains("not readable"));
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn a_sibling_without_a_chunk_declares_no_scope_and_does_not_block() {
        let (_d, wt) = chunk_wt(&[("chunk.md", "---\nfiles: [src/shared.rs]\n---\n")]);
        let db = db("claim-no-chunk-sibling").1;
        put(&db, NewDispatch::new("linear:A-1", &wt, "legacy")).unwrap();
        let prepared = prepare_chunk_admission(&db, &wt, "linear:A-1", "chunk.md").unwrap();
        assert!(prepared.siblings.is_empty());
        let result = db
            .claim_dispatch_admitted(
                NewDispatch {
                    chunk_path: Some("chunk.md"),
                    ..NewDispatch::new("linear:A-1", &wt, "coder")
                },
                2,
                None,
                Some(&prepared),
                None,
            )
            .unwrap();
        assert!(
            result.is_ok(),
            "legacy row without a chunk path is out of scope: {result:?}"
        );
    }

    #[test]
    fn retained_dispatch_put_chunk_uses_the_shared_admission_path() {
        let (_d, wt) = chunk_wt(&[
            ("chunk-1.md", "---\nfiles: [src/shared.rs]\n---\n"),
            ("chunk-2.md", "---\nfiles: [src/shared.rs]\n---\n"),
        ]);
        let db = db("put-chunk-scope").1;
        admitted_chunk_row(&db, &wt, "chunk-1.md");
        let result = claim_chunk_put(
            &db,
            NewDispatch {
                issue_id: "linear:A-1",
                worktree_path: &wt,
                agent_name: "coder",
                stage: Some("code"),
                parent_id: None,
                session_id: None,
                artifact_path: Some("put-handoff.md"),
                chunk_path: Some("chunk-2.md"),
            },
            3,
            None,
            LeadProof::Unbound,
        );
        // The public refusal names the policy, not the colliding paths (SMOKE-TRIAL: no internal detail).
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("overlap or prerequisite ownership could not be proven")
        );
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    // --- run-completion contract (THE-76) -----------------------------------

    /// A throwaway git repo with an initial commit, for the fact-gathering and
    /// gate tests (which need a real worktree for `git ls-files`/`git status`).
    fn git_repo(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        assert!(git_ok(&root, &["init", "-q"]), "git init");
        assert!(git_ok(&root, &["config", "user.email", "t@t"]));
        assert!(git_ok(&root, &["config", "user.name", "t"]));
        // The ambient global config may sign commits — a test repo must not
        // block on a passphrase prompt (the same isolation every other git
        // harness in the repo applies).
        assert!(git_ok(&root, &["config", "commit.gpgsign", "false"]));
        assert!(git_ok(
            &root,
            &["commit", "--allow-empty", "-q", "-m", "init"]
        ));
        (dir, root)
    }

    fn row_in(root: &std::path::Path, artifact: Option<&str>) -> AgentDispatch {
        AgentDispatch {
            id: 7,
            issue_id: "linear:THE-76".into(),
            worktree_path: root.to_string_lossy().into_owned(),
            agent_name: "coder".into(),
            dispatched_at_ms: 0,
            status: AgentDispatchStatus::Running,
            stage: Some("code".into()),
            parent_id: None,
            session_id: None,
            artifact_path: artifact.map(str::to_string),
            note: None,
            chunk_path: None,
            report: None,
            exit_code: None,
            exited_at_ms: None,
        }
    }

    const ARTIFACT: &str = ".thegn/pipeline/THE-76/code/7.md";

    fn commit_artifact(root: &std::path::Path) {
        let path = root.join(ARTIFACT);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# handoff").unwrap();
        assert!(git_ok(root, &["add", "--", ARTIFACT]));
        assert!(git_ok(root, &["commit", "-q", "-m", "artifact"]));
    }

    #[test]
    fn facts_for_a_row_without_artifact_are_all_false_and_skip_git() {
        let (_d, root) = git_repo("no-artifact");
        let f = verify_facts(&row_in(&root, None));
        assert_eq!(f.artifact, None);
        assert!(!f.exists && !f.tracked && !f.dirty);
        // A blank artifact is the same as none — never a path join of "".
        let f = verify_facts(&row_in(&root, Some("   ")));
        assert_eq!(f.artifact, None);
    }

    #[test]
    fn facts_distinguish_missing_untracked_and_committed_artifacts() {
        let (_d, root) = git_repo("facts");
        // Missing: no file, so nothing is tracked either.
        let f = verify_facts(&row_in(&root, Some(ARTIFACT)));
        assert_eq!(f.artifact.as_deref(), Some(ARTIFACT));
        assert!(!f.exists && !f.tracked);
        assert!(!f.artifact_probe_unknown);
        assert!(!f.dirty, "a fresh repo with one commit is clean");

        // Written but never committed: exists, but is not a handoff — the
        // exact pilot failure the gate exists to catch.
        let path = root.join(ARTIFACT);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "wip").unwrap();
        let f = verify_facts(&row_in(&root, Some(ARTIFACT)));
        assert!(f.exists && !f.tracked);
        assert!(!f.artifact_probe_unknown);
        // …and writing it left the worktree dirty (whole-tree read).
        assert!(f.dirty);

        // Staging is still not committing. The old `ls-files` check blessed
        // this exact state and allowed cleanup to erase the only copy.
        assert!(git_ok(&root, &["add", "--", ARTIFACT]));
        let f = verify_facts(&row_in(&root, Some(ARTIFACT)));
        assert!(f.exists && !f.tracked && f.dirty);
        assert!(!f.artifact_probe_unknown);

        // Committed: tracked, and the tree is clean again.
        commit_artifact(&root);
        let f = verify_facts(&row_in(&root, Some(ARTIFACT)));
        assert!(f.exists && f.tracked && !f.dirty);
        assert!(!f.artifact_probe_unknown);
    }

    #[test]
    fn git_text_local_returns_trimmed_output_and_empty_success() {
        let (_d, root) = git_repo("typed-read");
        assert!(
            git_text_local(&root, &["status", "--porcelain"])
                .unwrap()
                .is_empty()
        );
        let oid = git_text_local(&root, &["rev-parse", "--verify", "HEAD"]).unwrap();
        assert!(is_hex_oid(&oid));
    }

    #[test]
    fn git_text_local_reports_a_failing_git_as_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(git_text_local(dir.path(), &["rev-parse", "--show-toplevel"]).is_err());
    }

    #[test]
    fn git_exit_0_or_1_separates_exit_one_from_failure() {
        let (_d, root) = git_repo("exit01");
        commit_artifact(&root);
        assert_eq!(
            git_exit_0_or_1(&root, &["diff", "--quiet", "HEAD", "--", ARTIFACT]),
            Some(true)
        );
        std::fs::write(root.join(ARTIFACT), "changed").unwrap();
        assert_eq!(
            git_exit_0_or_1(&root, &["diff", "--quiet", "HEAD", "--", ARTIFACT]),
            Some(false)
        );
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            git_exit_0_or_1(dir.path(), &["merge-base", "--is-ancestor", "HEAD", "HEAD"]),
            None
        );
    }

    #[test]
    fn facts_for_an_unreadable_repository_are_untracked_with_unknown_state() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join(ARTIFACT);
        std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        std::fs::write(&artifact, "x").unwrap();

        let facts = verify_facts(&row_in(dir.path(), Some(ARTIFACT)));
        assert!(facts.exists);
        assert!(!facts.tracked);
        assert!(facts.artifact_probe_unknown);
        assert!(!facts.dirty);
        assert_eq!(
            facts.worktree_state,
            Some(pipeline_run::WorktreeState::Unknown)
        );
    }

    #[test]
    fn facts_refuse_a_row_bound_to_a_subdirectory_instead_of_the_worktree_root() {
        let (_d, root) = git_repo("wrong-worktree-binding");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("handoff.md"), "# handoff").unwrap();
        assert!(git_ok(&root, &["add", "--", "nested/handoff.md"]));
        assert!(git_ok(&root, &["commit", "-q", "-m", "handoff"]));
        let f = verify_facts(&row_in(&nested, Some("handoff.md")));
        assert!(f.exists, "the file exists under the supplied path");
        assert!(!f.tracked, "a nested path is not the row's worktree root");
    }

    // Symlink-at-the-artifact-path is a POSIX shape (creating one on Windows
    // needs a privilege the runners lack), so the test is a no-op there.
    #[test]
    fn the_done_gate_refuses_a_symlinked_artifact_even_when_committed() {
        if !cfg!(unix) {
            return;
        }
        // A committed *symlink* at the artifact path is `tracked` (the link
        // itself is in the index) but redirects the Lead's artifact read at
        // whatever the worker pointed it at. `exists` must follow the link's
        // metadata, not its target: the gate reads it as missing and refuses.
        let (_d, root) = git_repo("symlink");
        let path = root.join(ARTIFACT);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        crate::platform::symlink_file(std::path::Path::new("/etc/passwd"), &path).unwrap();
        assert!(std::path::Path::new(&path).exists(), "the target is real");
        // Commit the link as-is — NOT via `commit_artifact`, whose `fs::write`
        // would follow the symlink and write through it.
        assert!(git_ok(&root, &["add", "--", ARTIFACT]));
        assert!(git_ok(&root, &["commit", "-q", "-m", "link"]));
        let f = verify_facts(&row_in(&root, Some(ARTIFACT)));
        assert!(f.tracked, "the link itself is in the index");
        assert!(!f.exists, "a symlink is not the artifact");
        let err = done_gate(&row_in(&root, Some(ARTIFACT)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn artifact_chain_accepts_plain_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".thegn/pipeline/linear-X/code")).unwrap();
        assert!(artifact_chain_is_plain(
            dir.path(),
            ".thegn/pipeline/linear-X/code/1.md"
        ));
        assert!(artifact_chain_is_plain(dir.path(), "handoff.md"));
    }

    #[test]
    fn artifact_chain_refuses_a_symlinked_parent() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("pipeline/linear-X")).unwrap();
        // The link target really has `code/`, so only the symlink can cause the
        // inner-level refusal below (a link-following helper would accept it).
        std::fs::create_dir_all(elsewhere.join("code")).unwrap();
        std::fs::write(elsewhere.join("code/1.md"), "x").unwrap();
        std::fs::write(elsewhere.join("x.md"), "x").unwrap();
        let root = dir.path().join("wt");
        std::fs::create_dir_all(&root).unwrap();
        crate::platform::test_symlink(&elsewhere, &root.join(".thegn")).unwrap();
        assert!(!artifact_chain_is_plain(&root, ".thegn/x.md"));

        // A link at an inner level is refused too.
        let root2 = dir.path().join("wt2");
        std::fs::create_dir_all(root2.join(".thegn/pipeline")).unwrap();
        crate::platform::test_symlink(&elsewhere, &root2.join(".thegn/pipeline/linear-X")).unwrap();
        assert!(elsewhere.join("code/1.md").is_file());
        assert!(!artifact_chain_is_plain(
            &root2,
            ".thegn/pipeline/linear-X/code/1.md"
        ));
    }

    #[test]
    fn artifact_chain_refuses_traversal_and_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../x.md", "/etc/passwd", "a/../b.md", "./a.md", ""] {
            assert!(!artifact_chain_is_plain(dir.path(), bad), "{bad:?}");
        }
    }

    #[test]
    fn artifact_chain_verify_facts_reports_absent_through_a_symlinked_parent() {
        // Real directories: the file is seen (runs everywhere).
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let file = real.join(ARTIFACT);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "# handoff").unwrap();
        assert!(verify_facts(&row_in(&real, Some(ARTIFACT))).exists);

        if !crate::platform::test_symlink_supported() {
            return;
        }
        let elsewhere = dir.path().join("elsewhere");
        let moved = elsewhere.join("pipeline/THE-76/code/7.md");
        std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
        std::fs::write(&moved, "# handoff").unwrap();
        let root = dir.path().join("wt");
        std::fs::create_dir_all(&root).unwrap();
        crate::platform::test_symlink(&elsewhere, &root.join(".thegn")).unwrap();
        let facts = verify_facts(&row_in(&root, Some(ARTIFACT)));
        assert!(
            !facts.exists,
            "an artifact behind a symlinked parent is absent"
        );
        assert_eq!(
            facts.artifact_content,
            pipeline_run::ArtifactContent::NotRead
        );
    }

    #[test]
    fn the_done_gate_refuses_a_missing_artifact_and_passes_a_committed_one() {
        let (_d, root) = git_repo("gate");
        // Missing artifact: refused, naming the artifact and the way out.
        let err = done_gate(&row_in(&root, Some(ARTIFACT)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not verifiably finished"), "{err}");
        assert!(err.contains(ARTIFACT), "{err}");
        assert!(err.contains("dispatch verify 7"), "{err}");
        assert!(err.contains("--force"), "{err}");

        // Untracked artifact: still refused — a session exiting is not a
        // handoff.
        let path = root.join(ARTIFACT);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "wip").unwrap();
        let err = done_gate(&row_in(&root, Some(ARTIFACT)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not committed and clean in HEAD"), "{err}");

        // Committed artifact AND a report: the gate passes. (THE-88: the
        // report is the second of the two gates; a row with an artifact
        // but no report is refused with a reason that names
        // `dispatch report`. That refusal is exercised in
        // `facts_record_report_present_and_done_gate_names_the_report_command`.)
        commit_artifact(&root);
        let mut row = row_in(&root, Some(ARTIFACT));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        done_gate(&row).unwrap();

        // Editing the artifact after its commit blocks: HEAD no longer holds
        // the handoff being presented to the reviewer.
        std::fs::write(root.join(ARTIFACT), "post-commit edit").unwrap();
        done_gate(&row).unwrap_err();

        // Unrelated worktree dirt remains informational and never blocks the
        // committed artifact.
        std::fs::write(root.join(ARTIFACT), "# handoff").unwrap();
        std::fs::write(root.join("unrelated.txt"), "wip").unwrap();
        done_gate(&row).unwrap();
    }

    #[test]
    fn the_done_gate_passes_by_construction_for_a_row_without_artifact() {
        let (_d, root) = git_repo("gate-none");
        let mut row = row_in(&root, None);
        row.stage = None;
        done_gate(&row).unwrap();
    }

    #[test]
    fn the_done_gate_refuses_a_pipeline_reservation_without_artifact() {
        let (_d, root) = git_repo("gate-reservation");
        let row = row_in(&root, None);
        let facts = verify_facts(&row);
        assert_eq!(facts.stage.as_deref(), Some("code"));
        let err = done_gate(&row).unwrap_err().to_string();
        assert!(
            err.contains("no artifact path") && err.contains("publish"),
            "{err}"
        );
        assert!(err.contains("--force"), "{err}");
    }

    #[test]
    fn committed_artifact_with_fail_report_cannot_be_completed_or_reaped_done() {
        let (_db_dir, db) = db("fail-report-done-gate");
        let (_worktree_dir, root) = git_repo("fail-report-worktree");
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                artifact_path: None,
                ..NewDispatch::new("linear:THE-269", root.to_str().unwrap(), "coder")
            })
            .unwrap();
        let artifact = pipeline_run::artifact_path("linear:THE-269", "code", id);
        let path = root.join(&artifact);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "# handoff").unwrap();
        assert!(git_ok(&root, &["add", "--", artifact.as_str()]));
        assert!(git_ok(&root, &["commit", "-q", "-m", "artifact"]));
        let run = db
            .publish_dispatch_run(id, "fail-session", &artifact)
            .unwrap();
        assert_eq!(run, thegn_core::issue::DispatchRunPublishOutcome::Published);
        write_report(&db, id, "FAIL: tests failed", false).unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(1)).unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        let done_error = done_gate_bound(&db, &row).unwrap_err().to_string();
        assert!(
            done_error.contains("verdict is fail") && done_error.contains("Lead"),
            "{done_error}"
        );
        let plan = reap_plan_rows(&[row], Some(&[]), &HashMap::new());
        assert_eq!(plan.len(), 1);
        assert!(!matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::CloseDone
        ));
        assert!(matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::NeedsDecision { why } if why.contains("FAIL") && why.contains("Lead")
        ));
    }

    // --- THE-88: report / note / status verbs ------------------------------

    /// THE-88: `dispatch report <id> --text …` validates through
    /// `report_text` (empty/oversize), writes via `set_dispatch_report`,
    /// and the row is what the DB says it is. Refuses an unknown row.
    #[test]
    fn dispatch_report_writes_overwrites_and_refuses_an_unknown_row() {
        let (_d, db) = db("report-write");
        let row = put(&db, NewDispatch::new("linear:A-1", "/wt/a", "claude")).unwrap();
        // First write: stored verbatim (trimmed by the core validator).
        write_report(&db, row.id, "  verdict: done  ", false).unwrap();
        let after = db.get_dispatch(row.id).unwrap().unwrap();
        assert_eq!(after.report.as_deref(), Some("verdict: done"));

        // Second write: last write wins, the report is overwriteable.
        write_report(&db, row.id, "verdict: blocked", false).unwrap();
        let after = db.get_dispatch(row.id).unwrap().unwrap();
        assert_eq!(after.report.as_deref(), Some("verdict: blocked"));

        // Empty text is refused verbatim (the core caps, not thegn).
        let err = write_report(&db, row.id, "   ", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not be empty"), "{err}");

        // Unknown row is refused by name.
        let err = write_report(&db, 99, "x", false).unwrap_err().to_string();
        assert!(err.contains("99"), "{err}");
    }

    /// THE-88: `dispatch note <id> --text …` appends and returns the note id.
    #[test]
    fn dispatch_note_appends_and_assigns_ids_in_order() {
        let (_d, db) = db("note-append");
        let row = put(&db, NewDispatch::new("linear:A-1", "/wt/a", "claude")).unwrap();
        write_note(&db, row.id, "first", false).unwrap();
        // Second append: ids are monotonic and the second text is what we wrote.
        // `write_note` validates through the same core policy as the report.
        write_note(&db, row.id, "second", false).unwrap();
        let all = db.dispatch_notes(row.id, None, 0).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].text, "first");
        assert_eq!(all[1].text, "second");
        let inserted = db.append_dispatch_note_record(row.id, "direct").unwrap();
        assert_eq!(inserted.text, "direct");
        assert_eq!(inserted.dispatch_id, row.id);
        let json = note_json(row.id, &inserted);
        assert_eq!(json["note_id"], inserted.id);
        assert_eq!(json["created_at_ms"], inserted.created_at_ms);
        // Unknown row refused.
        let err = write_note(&db, 99, "x", false).unwrap_err().to_string();
        assert!(err.contains("99"), "{err}");
        // Empty text refused verbatim.
        let err = write_note(&db, row.id, "  ", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not be empty"), "{err}");
    }

    /// THE-88: `dispatch status` filters active by default, returns the row
    /// verbatim in row mode, and composes the `digest` fact faithfully.
    #[test]
    fn dispatch_status_filters_active_and_reads_row_verbatim() {
        let (_d, db) = db("status-filter");
        let active = put(&db, NewDispatch::new("linear:A", "/wt/a", "claude")).unwrap();
        // Terminal row: present in DB but filtered out of the default read.
        let mut done = NewDispatch::new("linear:A", "/wt/a", "claude");
        done.stage = Some("review");
        let done = put(&db, done).unwrap();
        db.update_dispatch_status(done.id, AgentDispatchStatus::Done)
            .unwrap();
        // The active row gets a report and a note; the digest must carry
        // both, and the row-mode read must return the report verbatim.
        write_report(&db, active.id, "verdict: done", false).unwrap();
        write_note(&db, active.id, "first", false).unwrap();

        // List mode: only the active row (no `all`, no `row`).
        read_status(&db, None, None, false, HistoryPage::default(), false).unwrap();
        // Row mode: that one active row, report under `report:`.
        read_status(
            &db,
            Some(active.id),
            None,
            false,
            HistoryPage::default(),
            false,
        )
        .unwrap();
        // `--all` would include the done row, but we don't capture stdout
        // here; the contract is asserted in the digest composition below.

        // Unknown row mode is refused with the id named.
        let err =
            read_status(&db, Some(99), None, false, HistoryPage::default(), false).unwrap_err();
        assert!(err.to_string().contains("99"), "{err}");

        // The notes read is since-filtered and bounded to the newest 20;
        // the DB convention remains oldest-first within that bounded set.
        let notes = db.dispatch_notes(active.id, None, 0).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].text, "first");
    }

    /// THE-88: `verify_facts` populates `report_present` from the row's
    /// report column. The done gate's refusal text names the `dispatch
    /// report` command as the fix when artifact is set but report is empty.
    #[test]
    fn facts_record_report_present_and_done_gate_names_the_report_command() {
        let (_d, root) = git_repo("facts-report");
        commit_artifact(&root);
        // No report yet: facts reflect that, and the done gate refuses with
        // a reason that names `dispatch report` (chunk-1 added the rule;
        // chunk-2 pins the test surface).
        let mut row = row_in(&root, Some(ARTIFACT));
        let f = verify_facts(&row);
        assert!(!f.report_present, "no report on the row");
        let err = done_gate(&row).unwrap_err().to_string();
        assert!(err.contains("dispatch report"), "{err}");

        // Filing a report with structured gate evidence flips
        // `report_present` on and the gate passes.
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let f = verify_facts(&row);
        assert!(f.report_present);
        done_gate(&row).unwrap();

        // A blank/whitespace report is the same as none.
        row.report = Some("   \n  ".into());
        let f = verify_facts(&row);
        assert!(!f.report_present, "whitespace-only is not present");
    }

    // --- verification snapshot consistency (THE-1945) -----------------------

    #[test]
    fn verify_snapshot_stable_worktree_keeps_its_facts() {
        let (_d, root) = git_repo("snap-stable");
        commit_artifact(&root);
        let f = verify_facts_observed(&row_in(&root, Some(ARTIFACT)), None, &mut || {});
        assert!(f.exists);
        assert!(f.tracked);
        assert_eq!(f.worktree_state, Some(pipeline_run::WorktreeState::Clean));
        assert_eq!(f.artifact_content, pipeline_run::ArtifactContent::Valid);
    }

    #[test]
    fn verify_snapshot_head_moving_mid_verification_is_unknown() {
        let (_d, root) = git_repo("snap-head");
        commit_artifact(&root);
        let f = verify_facts_observed(&row_in(&root, Some(ARTIFACT)), None, &mut || {
            std::fs::write(root.join("other.txt"), "x").unwrap();
            assert!(git_ok(&root, &["add", "other.txt"]));
            assert!(git_ok(&root, &["commit", "-q", "-m", "moved"]));
        });
        assert_eq!(f.worktree_state, Some(pipeline_run::WorktreeState::Unknown));
        assert!(!f.dirty);
    }

    #[test]
    fn reap_keeps_a_newly_committed_handoff_unknown_when_it_appears_mid_observation() {
        let (_d, root) = git_repo("reap-snap-head");
        let row = row_in(&root, Some(ARTIFACT));
        let facts = verify_facts_observed(&row, None, &mut || commit_artifact(&root));
        assert!(
            !facts.exists,
            "the initial metadata observation saw no file"
        );
        assert!(facts.artifact_snapshot_moved);

        let reap = reap_facts(&facts, pipeline_reap::WorkerLiveness::Exited, false);
        assert!(matches!(
            pipeline_reap::classify(&row, &reap),
            pipeline_reap::ReapVerdict::Unknown { why } if why.contains("retry the reap")
        ));

        let stable_missing_row = row_in(&root, Some(".thegn/pipeline/THE-76/code/8.md"));
        let stable_missing = verify_facts(&stable_missing_row);
        assert!(!stable_missing.exists);
        assert!(!stable_missing.artifact_snapshot_moved);
        let stable_reap = reap_facts(
            &stable_missing,
            pipeline_reap::WorkerLiveness::Exited,
            false,
        );
        assert!(matches!(
            pipeline_reap::classify(&stable_missing_row, &stable_reap),
            pipeline_reap::ReapVerdict::MarkFailed { why } if why.contains("never written")
        ));
    }

    #[test]
    fn verify_snapshot_artifact_rewritten_mid_verification_is_unknown() {
        let (_d, root) = git_repo("snap-artifact");
        commit_artifact(&root);
        let f = verify_facts_observed(&row_in(&root, Some(ARTIFACT)), None, &mut || {
            std::fs::write(root.join(ARTIFACT), "# rewritten after the content read\n").unwrap();
        });
        assert_eq!(f.worktree_state, Some(pipeline_run::WorktreeState::Unknown));
    }

    #[test]
    fn verify_snapshot_unknown_state_is_a_typed_refusal() {
        let (_d, root) = git_repo("snap-refusal");
        commit_artifact(&root);
        let f = verify_facts_observed(&row_in(&root, Some(ARTIFACT)), None, &mut || {
            std::fs::write(root.join(ARTIFACT), "# rewritten after the content read\n").unwrap();
        });
        let report = pipeline_run::verify_report(&f);
        assert!(!report.ok);
        assert!(
            report
                .refusals
                .contains(&pipeline_run::VerifyRefusal::WorktreeUnknown)
        );
    }

    #[test]
    fn verify_snapshot_unreadable_head_is_unknown() {
        let (_d, root) = git_repo("snap-nohead");
        commit_artifact(&root);
        let f = verify_facts_observed(&row_in(&root, Some(ARTIFACT)), None, &mut || {
            std::fs::rename(root.join(".git"), root.join(".git-gone")).unwrap();
        });
        assert_eq!(f.worktree_state, Some(pipeline_run::WorktreeState::Unknown));
    }

    #[test]
    fn verify_snapshot_plain_row_without_artifact_skips_the_hook() {
        let (_d, root) = git_repo("snap-plain");
        let ran = std::cell::Cell::new(false);
        let f = verify_facts_observed(&row_in(&root, None), None, &mut || ran.set(true));
        assert_eq!(f.artifact, None);
        assert!(!ran.get());
    }

    /// THE-88: `row_report_artifact_db` returns the row's `report` and
    /// `artifact_path` after a wake, and `(None, None)` for a reaped row.
    #[test]
    fn row_report_artifact_reads_the_row_and_tolerates_a_miss() {
        let (_d, db) = db("wake-row");
        let row = put(
            &db,
            NewDispatch {
                artifact_path: Some(".thegn/pipeline/A/1.md"),
                ..NewDispatch::new("linear:A", "/wt/a", "claude")
            },
        )
        .unwrap();
        // Initial: report absent, artifact path present from the put.
        assert_eq!(
            row_report_artifact_db(&db, row.id).unwrap(),
            (None, Some(".thegn/pipeline/A/1.md".to_string()))
        );
        // Worker files a report: both fields populated.
        write_report(&db, row.id, "verdict: done", false).unwrap();
        assert_eq!(
            row_report_artifact_db(&db, row.id).unwrap(),
            (
                Some("verdict: done".to_string()),
                Some(".thegn/pipeline/A/1.md".to_string())
            )
        );
        // Missing row: reaped mid-wake, both nulls, no error.
        assert_eq!(
            row_report_artifact_db(&db, 9_999_999).unwrap(),
            (None, None)
        );
    }

    #[test]
    fn wait_only_treats_a_control_404_as_a_gone_wake() {
        let not_found = anyhow::Error::new(thegn_svc::control::client::ControlRequestError::new(
            404,
            "not found: session s1",
        ));
        assert_eq!(
            classify_wait_outcome(Err(not_found)).unwrap(),
            (true, None, true)
        );

        let transport = anyhow::anyhow!("connect control endpoint: connection reset");
        let err = classify_wait_outcome(Err(transport)).unwrap_err();
        assert!(err.to_string().contains("connection reset"), "{err}");

        let forbidden = anyhow::Error::new(thegn_svc::control::client::ControlRequestError::new(
            403,
            "missing required scope",
        ));
        assert!(classify_wait_outcome(Err(forbidden)).is_err());
    }

    #[test]
    fn wake_response_and_db_read_errors_are_not_timeouts_or_missing_rows() {
        let err = classify_wait_outcome(Ok(serde_json::json!({"exit_code": 0}))).unwrap_err();
        assert!(err.to_string().contains("malformed wait response"), "{err}");
        assert!(
            classify_wait_outcome(Ok(serde_json::json!({
                "matched": true,
                "exit_code": "0"
            })))
            .is_err()
        );

        let err =
            row_report_artifact_from(Err(anyhow::anyhow!("database is corrupt"))).unwrap_err();
        assert!(err.to_string().contains("database is corrupt"), "{err}");
    }

    #[test]
    fn daemon_connect_failure_produces_unknown_liveness() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ids = rt.block_on(query_live_sessions(
            std::time::Duration::from_secs(1),
            || async { Err(anyhow::anyhow!("connect refused")) },
            |_client: ()| async { Ok(Vec::new()) },
        ));
        assert_eq!(ids, None, "connect failure must be unknown, not empty");
    }

    #[test]
    fn daemon_session_list_failure_produces_unknown_liveness() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ids = rt.block_on(query_live_sessions(
            std::time::Duration::from_secs(1),
            || async { Ok::<_, anyhow::Error>(()) },
            |_client: ()| async { Err(anyhow::anyhow!("session list failed")) },
        ));
        assert_eq!(ids, None, "list failure must be unknown, not empty");
    }

    #[test]
    fn daemon_session_query_timeout_produces_unknown_liveness() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ids = rt.block_on(query_live_sessions(
            std::time::Duration::from_millis(1),
            std::future::pending::<anyhow::Result<()>>,
            |_client: ()| async { Ok(Vec::new()) },
        ));
        assert_eq!(ids, None, "timeout must be unknown, not empty");
    }

    #[test]
    fn reachable_empty_session_list_still_reaps_a_durably_exited_row() {
        let mut row = row_in(std::path::Path::new("/unused"), None);
        row.exit_code = Some(0);
        row.exited_at_ms = Some(1);
        let plan = reap_plan_rows(&[row], Some(&[]), &HashMap::new());
        assert!(matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::MarkFailed { .. }
        ));
    }

    #[test]
    fn daemon_parked_row_is_failed_only_when_its_session_is_confirmed_gone() {
        let mut parked = row_in(std::path::Path::new("/unused"), None);
        parked.status = AgentDispatchStatus::WaitingHuman;
        parked.note = Some("reaped (daemon): worker vanished; parked for a supervisor".into());
        parked.session_id = Some("parked-session".into());

        let gone = reap_plan_rows(std::slice::from_ref(&parked), Some(&[]), &HashMap::new());
        assert!(matches!(
            &gone[0].verdict,
            pipeline_reap::ReapVerdict::MarkFailed { why }
                if why.contains("session no longer exists")
        ));

        let live_ids = vec![String::from("parked-session")];
        let live = reap_plan_rows(
            std::slice::from_ref(&parked),
            Some(&live_ids),
            &HashMap::new(),
        );
        assert_eq!(live[0].verdict, pipeline_reap::ReapVerdict::Live);

        let unavailable = reap_plan_rows(std::slice::from_ref(&parked), None, &HashMap::new());
        assert!(matches!(
            &unavailable[0].verdict,
            pipeline_reap::ReapVerdict::Unknown { .. }
        ));
    }

    #[test]
    fn reap_apply_closes_a_gone_daemon_parked_row_with_a_reason() {
        let (_dir, db) = db("reap-daemon-parked");
        let id = put(
            &db,
            NewDispatch {
                session_id: Some("gone-session"),
                ..NewDispatch::new("linear:THE-3688", "/unused", "worker")
            },
        )
        .unwrap()
        .id;
        db.update_dispatch_status_with_note(
            id,
            AgentDispatchStatus::WaitingHuman,
            "reaped (daemon): worker exited without a handoff; parked for a supervisor",
        )
        .unwrap();

        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert!(matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::MarkFailed { .. }
        ));
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(row.status, AgentDispatchStatus::Failed);
        let notes = db.dispatch_notes(id, None, 0).unwrap();
        assert!(
            notes
                .last()
                .is_some_and(|note| { note.text.contains("session no longer exists") })
        );
    }

    #[test]
    fn reap_does_not_apply_an_old_verdict_to_a_reparked_replacement_run() {
        let (_dir, db) = db("reap-replacement-park-fence");
        let row = put(
            &db,
            NewDispatch {
                session_id: Some("old-session"),
                ..NewDispatch::new("linear:THE-3688", "/unused", "worker")
            },
        )
        .unwrap();
        db.update_dispatch_status_with_note(
            row.id,
            AgentDispatchStatus::WaitingHuman,
            "reaped (daemon): old worker exited; parked for a supervisor",
        )
        .unwrap();
        let old_run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert!(matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::MarkFailed { .. }
        ));

        assert!(
            db.compare_and_set_dispatch_status(
                row.id,
                AgentDispatchStatus::WaitingHuman,
                AgentDispatchStatus::Spawning,
                None,
            )
            .unwrap()
        );
        assert!(
            db.compare_and_set_dispatch_retry_run(
                row.id,
                AgentDispatchStatus::Spawning,
                "replacement-session",
                "handoff.md",
            )
            .unwrap()
        );
        db.update_dispatch_status_with_note(
            row.id,
            AgentDispatchStatus::WaitingHuman,
            "operator explicitly parked the replacement run",
        )
        .unwrap();
        let replacement = db.dispatch_run_ref(row.id).unwrap().unwrap();
        assert_ne!(old_run.run_gen, replacement.run_gen);

        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        let after = db.get_dispatch(row.id).unwrap().unwrap();
        assert_eq!(after.status, AgentDispatchStatus::WaitingHuman);
        let notes = db.dispatch_notes(row.id, None, 0).unwrap();
        assert_eq!(
            notes.last().unwrap().text,
            "operator explicitly parked the replacement run"
        );
    }

    #[test]
    fn reap_plan_is_limited_to_oldest_active_rows_and_reports_truncation() {
        let (_dir, db) = db("reap-plan-limit");
        let oldest = put(
            &db,
            NewDispatch {
                session_id: Some("old-session"),
                ..NewDispatch::new("linear:THE-259-old", "/unused", "worker")
            },
        )
        .unwrap();
        db.update_dispatch_status(oldest.id, AgentDispatchStatus::Running)
            .unwrap();
        let newer = put(
            &db,
            NewDispatch {
                session_id: Some("new-session"),
                ..NewDispatch::new("linear:THE-259-new", "/unused", "worker")
            },
        )
        .unwrap();
        db.update_dispatch_status(newer.id, AgentDispatchStatus::Running)
            .unwrap();

        let (plan, _run_refs, _evidence, truncated) = reap_plan_limited(&db, None, 1).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].id, oldest.id);
        assert!(truncated, "the second active row must set truncation");
    }

    #[test]
    fn status_missing_row_keeps_the_exact_id_error() {
        let (_dir, db) = db("status-missing-row-error");
        let err =
            read_status(&db, Some(9876), None, false, HistoryPage::default(), false).unwrap_err();
        assert_eq!(err.to_string(), "no dispatch with id 9876");
    }

    #[test]
    fn live_worker_is_never_marked_failed_or_done_while_daemon_query_is_unavailable() {
        use thegn_core::store::NotificationStore;
        let (_dir, db) = db("unknown-liveness");
        let id = put(
            &db,
            NewDispatch {
                session_id: Some("possibly-live-session"),
                ..NewDispatch::new("linear:THE-209", "/wt/209", "worker")
            },
        )
        .unwrap()
        .id;
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();

        let (plan, run_refs, evidence) = reap_plan(&db, None).unwrap();
        assert_eq!(plan[0].verdict.token(), "unknown");
        assert_eq!(pipeline_reap::summarize(&plan).actionable(), 0);
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Running,
            "unavailable daemon liveness must not fail or close a possibly-live worker"
        );
    }

    #[test]
    fn reap_plan_cannot_close_a_relaunched_run() {
        let (_dir, db) = db("reap-relaunch-fence");
        let row = put(
            &db,
            NewDispatch {
                session_id: Some("old-session"),
                ..NewDispatch::new("linear:THE-242", "/unused", "worker")
            },
        )
        .unwrap();
        db.update_dispatch_status(row.id, AgentDispatchStatus::Running)
            .unwrap();
        let old_run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        db.stamp_dispatch_exit(&old_run, Some(1)).unwrap();
        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert!(matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::MarkFailed { .. }
        ));
        assert!(
            db.compare_and_set_dispatch_status(
                row.id,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Spawning,
                None,
            )
            .unwrap()
        );
        assert!(
            db.compare_and_set_dispatch_retry_run(
                row.id,
                AgentDispatchStatus::Spawning,
                "new-session",
                "artifact.md",
            )
            .unwrap()
        );

        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        let after = db.get_dispatch(row.id).unwrap().unwrap();
        let new_run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        assert_eq!(after.status, AgentDispatchStatus::Running);
        assert_eq!(after.session_id.as_deref(), Some("new-session"));
        assert_eq!(new_run.run_gen, old_run.run_gen + 1);
    }

    #[test]
    fn reap_plan_applies_exit_stamp_for_running_row_without_session() {
        let (_dir, db) = db("reap-sessionless-running");
        let row = put(
            &db,
            NewDispatch {
                session_id: None,
                ..NewDispatch::new("linear:THE-242", "/unused", "worker")
            },
        )
        .unwrap();
        db.update_dispatch_status(row.id, AgentDispatchStatus::Running)
            .unwrap();
        let run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        assert_eq!(run.session_id, "");
        db.stamp_dispatch_exit(&run, Some(1)).unwrap();

        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert!(matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::MarkFailed { .. }
        ));
        assert!(run_refs.contains_key(&row.id));
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        assert_eq!(
            db.get_dispatch(row.id).unwrap().unwrap().status,
            AgentDispatchStatus::Failed
        );
    }

    #[test]
    fn reap_apply_parks_a_plain_run_with_an_unobserved_exit_code() {
        let (_dir, db) = db("reap-plain-no-code");
        let row = put(
            &db,
            NewDispatch {
                session_id: Some("gone-session"),
                ..NewDispatch::new("linear:THE-4638", "/unused", "worker")
            },
        )
        .unwrap();
        db.update_dispatch_status(row.id, AgentDispatchStatus::Running)
            .unwrap();
        let run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, None).unwrap();

        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert_eq!(plan[0].verdict.token(), "park");
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        let parked = db.get_dispatch(row.id).unwrap().unwrap();
        assert_eq!(parked.status, AgentDispatchStatus::WaitingHuman);
        let notes = db.dispatch_notes(row.id, None, 0).unwrap();
        assert!(notes.last().unwrap().text.contains("restarted"));

        // A row the daemon parked for the same reason stays parked too.
        db.append_dispatch_note(row.id, "reaped (daemon): exit code unobserved")
            .unwrap();
        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert_eq!(plan[0].verdict.token(), "needs-decision");
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        assert_eq!(
            db.get_dispatch(row.id).unwrap().unwrap().status,
            AgentDispatchStatus::WaitingHuman
        );
    }

    #[test]
    fn reap_apply_closes_a_cleanly_exited_plain_run_done() {
        let (_dir, db) = db("reap-plain-exit-0");
        let row = put(
            &db,
            NewDispatch {
                session_id: Some("gone-session"),
                ..NewDispatch::new("linear:THE-4638", "/unused", "worker")
            },
        )
        .unwrap();
        db.update_dispatch_status(row.id, AgentDispatchStatus::Running)
            .unwrap();
        let run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(0)).unwrap();

        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert_eq!(plan[0].verdict, pipeline_reap::ReapVerdict::CloseDone);
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        assert_eq!(
            db.get_dispatch(row.id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
        let notes = db.dispatch_notes(row.id, None, 0).unwrap();
        assert_eq!(notes.last().unwrap().text, "reaped: plain worker exited 0");
    }

    /// A live or unknown worker is decided without the artifact facts, so the
    /// plan must not shell out to git for it: only the exited row is verified.
    #[test]
    fn reap_plan_verifies_only_rows_whose_worker_has_exited() {
        let (_d, root) = git_repo("reap-skip-live");
        commit_artifact(&root);
        let row = |id: i64, session: &str, exit_code: Option<i64>| {
            let mut row = row_in(&root, Some(ARTIFACT));
            row.id = id;
            row.session_id = Some(session.into());
            row.exit_code = exit_code;
            row
        };
        let rows = vec![
            row(1, "live-session", None),
            row(2, "absent-session", None),
            row(3, "exited-session", Some(0)),
        ];
        let live_ids = vec!["live-session".to_string()];
        let passes = || VERIFY_GIT_PASSES.with(std::cell::Cell::get);

        let before = passes();
        let plan = reap_plan_rows(&rows, Some(&live_ids), &HashMap::new());
        assert_eq!(
            passes() - before,
            1,
            "only the exited row's worktree may be read through git"
        );
        let tokens: Vec<_> = plan.iter().map(|reap| reap.verdict.token()).collect();
        // The exited row's artifact is committed but it has no report.
        assert_eq!(tokens, ["live", "unknown", "needs-decision"]);

        // Without a daemon roster nothing is live, and the rows without an
        // exit stamp are still decided without git.
        let before = passes();
        let plan = reap_plan_rows(&rows, None, &HashMap::new());
        assert_eq!(passes() - before, 1);
        let tokens: Vec<_> = plan.iter().map(|reap| reap.verdict.token()).collect();
        assert_eq!(tokens, ["unknown", "unknown", "needs-decision"]);
    }

    #[test]
    fn reap_plan_uses_one_live_set_lookup_per_row() {
        let live_ids: Vec<String> = (0..16).map(|i| format!("live-{i}")).collect();
        let mut rows = Vec::new();
        let mut expected = Vec::new();
        let mut id = 0;
        for live in [true, false] {
            for i in 0..16 {
                id += 1;
                let mut row = row_in(std::path::Path::new("/unused"), None);
                row.id = id;
                row.status = AgentDispatchStatus::Running;
                row.session_id = Some(if live {
                    format!("live-{i}")
                } else {
                    format!("gone-{i}")
                });
                rows.push(row);
                expected.push(if live { "live" } else { "unknown" });
            }
        }
        for live in [true, false] {
            for i in 0..16 {
                id += 1;
                let mut row = row_in(std::path::Path::new("/unused"), None);
                row.id = id;
                row.status = AgentDispatchStatus::WaitingHuman;
                row.session_id = Some(if live {
                    format!("live-{i}")
                } else {
                    format!("gone-{i}")
                });
                row.note = Some("reaped (daemon): worker exited without a handoff".into());
                rows.push(row);
                expected.push(if live { "live" } else { "mark-failed" });
            }
        }

        let before = REAP_SESSION_PROBES.with(std::cell::Cell::get);
        let plan = reap_plan_rows(&rows, Some(&live_ids), &HashMap::new());
        assert_eq!(
            REAP_SESSION_PROBES.with(std::cell::Cell::get) - before,
            rows.len(),
            "one shared-set lookup per row, not a roster scan"
        );
        let tokens: Vec<_> = plan.iter().map(|reap| reap.verdict.token()).collect();
        assert_eq!(tokens, expected);
    }

    #[test]
    fn reap_worker_liveness_and_fact_need_follow_the_classifier() {
        use pipeline_reap::WorkerLiveness;
        let live: std::collections::HashSet<&str> = ["s-live"].into_iter().collect();
        let mut row = row_in(std::path::Path::new("/wt/none"), Some(ARTIFACT));
        row.session_id = Some("s-live".into());
        assert_eq!(
            reap_worker_liveness(&row, Some(&live)),
            WorkerLiveness::Live
        );
        assert_eq!(reap_worker_liveness(&row, None), WorkerLiveness::Unknown);
        row.session_id = Some("s-gone".into());
        assert_eq!(
            reap_worker_liveness(&row, Some(&live)),
            WorkerLiveness::Unknown
        );
        row.exited_at_ms = Some(1);
        assert_eq!(
            reap_worker_liveness(&row, Some(&live)),
            WorkerLiveness::Exited
        );

        assert!(reap_reads_artifact_facts(&row, WorkerLiveness::Exited));
        assert!(!reap_reads_artifact_facts(&row, WorkerLiveness::Live));
        assert!(!reap_reads_artifact_facts(&row, WorkerLiveness::Unknown));
        // A running plain run is decided by its exit code.
        let mut plain = row.clone();
        plain.status = AgentDispatchStatus::Running;
        plain.stage = None;
        assert!(reap_reads_artifact_facts(&plain, WorkerLiveness::Exited));
        plain.artifact_path = None;
        assert!(!reap_reads_artifact_facts(&plain, WorkerLiveness::Exited));
        // A parked plain row is failed or kept on liveness alone.
        row.status = AgentDispatchStatus::WaitingHuman;
        row.stage = None;
        assert_eq!(
            reap_worker_liveness(&row, Some(&live)),
            WorkerLiveness::Exited
        );
        assert!(!reap_reads_artifact_facts(&row, WorkerLiveness::Exited));
    }

    #[test]
    fn reap_plan_skips_spawning_rows_with_stale_exit_stamps() {
        let (_dir, db) = db("reap-spawning-stale-exit");
        let row = put(
            &db,
            NewDispatch {
                session_id: Some("old-session"),
                ..NewDispatch::new("linear:THE-242", "/unused", "worker")
            },
        )
        .unwrap();
        db.update_dispatch_status(row.id, AgentDispatchStatus::Running)
            .unwrap();
        let old_run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        db.stamp_dispatch_exit(&old_run, Some(1)).unwrap();
        assert!(
            db.compare_and_set_dispatch_status(
                row.id,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Spawning,
                None,
            )
            .unwrap()
        );

        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert!(matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::MarkFailed { .. }
        ));
        assert!(!run_refs.contains_key(&row.id));
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        assert_eq!(
            db.get_dispatch(row.id).unwrap().unwrap().status,
            AgentDispatchStatus::Spawning
        );
    }

    #[test]
    fn reap_facts_preserves_artifact_probe_and_snapshot_uncertainty() {
        let facts = pipeline_run::VerifyFacts {
            stage: Some("code".into()),
            artifact: Some("artifact.md".into()),
            artifact_identity: pipeline_run::ArtifactIdentity::Canonical,
            artifact_empty: false,
            artifact_content: pipeline_run::ArtifactContent::Valid,
            exists: true,
            tracked: false,
            artifact_probe_unknown: true,
            artifact_snapshot_moved: true,
            dirty: false,
            worktree_state: Some(pipeline_run::WorktreeState::Clean),
            report_present: true,
            report_verdict: pipeline_report::Verdict::Pass,
            report_gate_valid: true,
            report_commit_binding: pipeline_run::ReportCommitBinding::Bound,
        };
        let reap = reap_facts(&facts, pipeline_reap::WorkerLiveness::Exited, false);
        assert!(!reap.worktree_unknown);
        assert!(reap.artifact_probe_unknown);
        assert!(reap.artifact_snapshot_moved);
        assert_eq!(reap.worker, pipeline_reap::WorkerLiveness::Exited);
    }

    #[test]
    fn done_gate_refuses_an_unknown_worktree_status() {
        let facts = pipeline_run::VerifyFacts {
            stage: Some("code".into()),
            artifact: Some("artifact.md".into()),
            artifact_identity: pipeline_run::ArtifactIdentity::Canonical,
            artifact_empty: false,
            artifact_content: pipeline_run::ArtifactContent::Valid,
            exists: true,
            tracked: true,
            artifact_probe_unknown: false,
            artifact_snapshot_moved: false,
            dirty: false,
            worktree_state: Some(pipeline_run::WorktreeState::Unknown),
            report_present: true,
            report_verdict: pipeline_report::Verdict::Pass,
            report_gate_valid: true,
            report_commit_binding: pipeline_run::ReportCommitBinding::Bound,
        };
        let report = pipeline_run::verify_report(&facts);
        let error = require_done_report(1, report).unwrap_err().to_string();
        assert!(error.contains("verification snapshot moved"), "{error}");
    }

    #[test]
    fn worker_capability_route_table() {
        let token = Some("token");
        let actions = [
            (
                Action::Report {
                    id: 1,
                    text: "x".into(),
                    json: false,
                },
                WorkerRoute::ViaDaemon("token".into()),
            ),
            (
                Action::Note {
                    id: 1,
                    text: "x".into(),
                    json: false,
                },
                WorkerRoute::ViaDaemon("token".into()),
            ),
            (
                Action::Claim {
                    issue_id: "i".into(),
                    worktree_path: "/w".into(),
                    agent_name: "a".into(),
                    stage: "s".into(),
                    artifact: None,
                    parent: None,
                    chunk: None,
                    allow_duplicate: None,
                    allow_scope_overlap: None,
                    lease: None,
                    owner: None,
                    lease_gen: None,
                    admin: false,
                    why: None,
                    json: false,
                },
                WorkerRoute::Refused("claim"),
            ),
            (
                Action::Put {
                    issue_id: "i".into(),
                    worktree_path: "/w".into(),
                    agent_name: "a".into(),
                    stage: None,
                    parent: None,
                    session: None,
                    artifact: None,
                    chunk: None,
                    force: false,
                    force_reason: None,
                    lease: None,
                    owner: None,
                    lease_gen: None,
                    admin: false,
                    why: None,
                    json: false,
                },
                WorkerRoute::Refused("put"),
            ),
            (
                Action::SetStatus {
                    id: 1,
                    status: "done".into(),
                    force: false,
                    why: None,
                    lease: None,
                    owner: None,
                    lease_gen: None,
                    admin: false,
                    json: false,
                },
                WorkerRoute::Refused("set-status"),
            ),
            (
                Action::Lease {
                    action: "show".into(),
                    owner: None,
                    ttl: 300,
                    name: "lead".into(),
                    json: false,
                },
                WorkerRoute::Refused("lease"),
            ),
            (
                Action::Reap {
                    apply: true,
                    json: false,
                },
                WorkerRoute::Refused("reap --apply"),
            ),
            (
                Action::Reap {
                    apply: false,
                    json: false,
                },
                WorkerRoute::Local,
            ),
            (
                Action::List {
                    active: false,
                    limit: None,
                    before: None,
                    json: false,
                },
                WorkerRoute::Local,
            ),
            (Action::Verify { id: 1, json: false }, WorkerRoute::Local),
            (
                Action::Gate { id: 1, json: false },
                WorkerRoute::Refused("gate"),
            ),
            (
                Action::Commit {
                    id: 1,
                    msg_file: "m".into(),
                    trailer: Vec::new(),
                    json: false,
                },
                WorkerRoute::Refused("commit"),
            ),
            (
                Action::Wait {
                    row: Some(1),
                    any: false,
                    rows: Vec::new(),
                    all: false,
                    timeout: None,
                    json: false,
                },
                WorkerRoute::Local,
            ),
            (
                Action::Status {
                    row: None,
                    since: None,
                    all: false,
                    limit: None,
                    before: None,
                    json: false,
                },
                WorkerRoute::Local,
            ),
        ];
        for (action, expected) in actions {
            assert_eq!(worker_route(&action, token), expected);
            assert_eq!(worker_route(&action, None), WorkerRoute::Local);
        }
        assert_eq!(
            worker_route(
                &Action::Report {
                    id: 1,
                    text: String::new(),
                    json: false
                },
                Some("")
            ),
            WorkerRoute::ViaDaemon(String::new())
        );
    }

    #[test]
    fn worker_capability_refusal_names_the_supervisor_verb() {
        let message = WorkerCapabilityRefusal { verb: "claim" }.to_string();
        assert!(message.contains("dispatch claim"));
        assert!(message.contains("supervisor verb"));
        let token = "ab".repeat(32);
        let route = worker_route(
            &Action::Report {
                id: 1,
                text: "x".into(),
                json: false,
            },
            Some(&token),
        );
        assert!(!format!("{route:?}").contains(&token));
        let request = thegn_svc::control::DispatchWorkerWriteReq {
            text: "x".into(),
            token: token.clone(),
        };
        assert!(!format!("{request:?}").contains(&token));
    }

    #[test]
    fn worker_capability_record_report_matches_write_report() {
        let (_dir, db) = db("worker-report-record");
        let worktree = tempfile::tempdir().unwrap();
        let local_id = db
            .put_agent_dispatch(NewDispatch::new(
                "linear:THE-1037",
                worktree.path().to_str().unwrap(),
                "sh",
            ))
            .unwrap();
        let daemon_id = db
            .put_agent_dispatch(NewDispatch::new(
                "linear:THE-1037",
                worktree.path().to_str().unwrap(),
                "sh",
            ))
            .unwrap();
        write_report(&db, local_id, "findings: none\nnext: done", false).unwrap();
        let recorded = record_report(&db, daemon_id, "findings: none\nnext: done").unwrap();
        let local = db.get_dispatch(local_id).unwrap().unwrap();
        let daemon = db.get_dispatch(daemon_id).unwrap().unwrap();
        assert_eq!(local.report, daemon.report);
        assert_eq!(daemon.report.as_deref(), Some(recorded.validated.as_str()));
        assert_eq!(
            recorded.ungated,
            pipeline_report::pass_without_gate_evidence(&recorded.validated)
        );
    }

    fn commit_test_file(root: &std::path::Path, path: &str, contents: &str) {
        let full_path = root.join(path);
        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full_path, contents).unwrap();
        assert!(git_ok(root, &["add", "--", path]));
        assert!(git_ok(root, &["commit", "-q", "-m", "artifact"]));
    }

    #[test]
    fn canonical_artifact_readme_is_not_a_handoff() {
        let (_dir, root) = git_repo("canonical-readme");
        commit_test_file(&root, "README.md", "# unrelated\n");
        let mut row = row_in(&root, Some("README.md"));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let error = done_gate(&row).unwrap_err().to_string();
        assert!(error.contains("not this row's handoff"), "{error}");
    }

    #[test]
    fn canonical_artifact_prior_row_handoff_is_refused() {
        let (_dir, root) = git_repo("canonical-prior-row");
        let prior = ".thegn/pipeline/THE-76/code/6.md";
        commit_test_file(&root, prior, "# prior row\n");
        let mut row = row_in(&root, Some(prior));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let error = done_gate(&row).unwrap_err().to_string();
        assert!(error.contains("not this row's handoff"), "{error}");
    }

    #[test]
    fn canonical_artifact_other_stage_is_refused() {
        let (_dir, root) = git_repo("canonical-other-stage");
        let other_stage = ".thegn/pipeline/THE-76/review/7.md";
        commit_test_file(&root, other_stage, "# other stage\n");
        let mut row = row_in(&root, Some(other_stage));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let error = done_gate(&row).unwrap_err().to_string();
        assert!(error.contains("not this row's handoff"), "{error}");
    }

    #[test]
    fn canonical_artifact_other_issue_is_refused() {
        let (_dir, root) = git_repo("canonical-other-issue");
        let other_issue = ".thegn/pipeline/THE-77/code/7.md";
        commit_test_file(&root, other_issue, "# other issue\n");
        let mut row = row_in(&root, Some(other_issue));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let error = done_gate(&row).unwrap_err().to_string();
        assert!(error.contains("not this row's handoff"), "{error}");
    }

    #[test]
    fn canonical_artifact_empty_committed_file_is_refused() {
        let (_dir, root) = git_repo("canonical-empty");
        commit_test_file(&root, ARTIFACT, "");
        let mut row = row_in(&root, Some(ARTIFACT));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let error = done_gate(&row).unwrap_err().to_string();
        assert!(error.contains("is empty"), "{error}");
    }

    #[test]
    fn canonical_artifact_committed_handoff_verifies() {
        let (_dir, root) = git_repo("canonical-handoff");
        commit_artifact(&root);
        let mut row = row_in(&root, Some(ARTIFACT));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        done_gate(&row).unwrap();
    }

    #[test]
    fn canonical_artifact_binary_committed_file_is_refused() {
        let (_dir, root) = git_repo("canonical-binary");
        commit_test_file(&root, ARTIFACT, "a\0b");
        let mut row = row_in(&root, Some(ARTIFACT));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let error = done_gate(&row).unwrap_err().to_string();
        assert!(error.contains("binary (contains NUL)"), "{error}");
    }

    #[test]
    fn canonical_artifact_with_terminal_escape_is_refused() {
        let (_dir, root) = git_repo("canonical-terminal-control");
        commit_test_file(&root, ARTIFACT, "# x\x1b]52;c;x\x07");
        let mut row = row_in(&root, Some(ARTIFACT));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let error = done_gate(&row).unwrap_err().to_string();
        assert!(
            error.contains("terminal control or bidi override"),
            "{error}"
        );
    }

    #[test]
    fn canonical_artifact_over_the_byte_bound_is_refused() {
        let (_dir, root) = git_repo("canonical-too-large");
        let content = "x".repeat(pipeline_run::ARTIFACT_MAX_BYTES as usize + 1);
        commit_test_file(&root, ARTIFACT, &content);
        let mut row = row_in(&root, Some(ARTIFACT));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        let error = done_gate(&row).unwrap_err().to_string();
        assert!(error.contains("is larger than"), "{error}");
    }

    #[test]
    fn reap_plan_does_not_close_a_binary_handoff() {
        let (_dir, root) = git_repo("reap-binary-handoff");
        commit_test_file(&root, ARTIFACT, "a\0b");
        let mut row = row_in(&root, Some(ARTIFACT));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        row.exit_code = Some(0);
        let plan = reap_plan_rows(&[row], Some(&[]), &HashMap::new());
        assert_eq!(plan.len(), 1);
        assert!(
            matches!(
                &plan[0].verdict,
                pipeline_reap::ReapVerdict::NeedsDecision { why }
                    if why.contains("is not this row's non-empty canonical handoff")
            ),
            "binary handoff should be refused by the artifact check: {:?}",
            plan[0].verdict
        );
    }

    #[test]
    fn reap_plan_does_not_close_a_committed_readme_as_a_handoff() {
        let (_dir, root) = git_repo("reap-readme");
        commit_test_file(&root, "README.md", "# unrelated\n");
        let mut row = row_in(&root, Some("README.md"));
        row.report = Some("PASS\ngate: just test -- exit 0".into());
        row.exit_code = Some(0);
        let plan = reap_plan_rows(&[row], Some(&[]), &HashMap::new());
        assert_eq!(plan.len(), 1);
        assert!(
            !matches!(&plan[0].verdict, pipeline_reap::ReapVerdict::CloseDone),
            "a committed non-canonical artifact must not be reaped done"
        );
    }

    fn trusted_done_fixture(
        name: &str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Db,
        AgentDispatch,
        std::path::PathBuf,
    ) {
        let (repo_dir, root) = git_repo(name);
        let (db_dir, db) = db(name);
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                artifact_path: None,
                ..NewDispatch::new("linear:THE-1130", root.to_str().unwrap(), "coder")
            })
            .unwrap();
        let artifact = pipeline_run::artifact_path("linear:THE-1130", "code", id);
        assert_eq!(
            db.publish_dispatch_run(id, "trusted-session", &artifact)
                .unwrap(),
            thegn_core::issue::DispatchRunPublishOutcome::Published
        );
        let path = root.join(&artifact);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# trusted handoff\n").unwrap();
        assert!(git_ok(&root, &["add", "--", artifact.as_str()]));
        assert!(git_ok(&root, &["commit", "-q", "-m", "trusted artifact"]));
        db.set_dispatch_report(id, "PASS\ngate: just test -- exit 0")
            .unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        (repo_dir, db_dir, db, row, root)
    }

    fn record_current_gate_attestation(
        db: &Db,
        row: &AgentDispatch,
        root: &std::path::Path,
        log_path: &std::path::Path,
    ) {
        std::fs::write(log_path, "passed\n").unwrap();
        let worktree = std::fs::canonicalize(root).unwrap();
        let common = git_out_allow_empty(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap();
        let repo = std::fs::canonicalize(common.trim()).unwrap();
        let branch_ref = git_out_allow_empty(root, &["symbolic-ref", "-q", "HEAD"]).unwrap();
        let commit_oid =
            git_out_allow_empty(root, &["rev-parse", "--verify", "HEAD^{commit}"]).unwrap();
        let tree_oid =
            git_out_allow_empty(root, &["rev-parse", "--verify", "HEAD^{tree}"]).unwrap();
        let attestation = thegn_core::pipeline_gate_attest::GateAttestation {
            dispatch_row: row.id,
            repo: repo.display().to_string(),
            worktree: worktree.display().to_string(),
            branch_ref: branch_ref.trim().to_string(),
            commit_oid: commit_oid.trim().to_string(),
            tree_oid: tree_oid.trim().to_string(),
            command: "just test".to_string(),
            started_ms: 1,
            ended_ms: 2,
            exit: Some(0),
            log_path: log_path.display().to_string(),
            runner: thegn_core::pipeline_gate_attest::GateRunner::LeadRunner,
        };
        db.record_gate_attestation(
            &attestation,
            thegn_core::pipeline_gate_attest::GateOutcome::Passed,
            "",
        )
        .unwrap();
    }

    #[test]
    fn trusted_done_refuses_pass_without_attestation() {
        let (_repo_dir, _db_dir, db, row, _root) = trusted_done_fixture("trusted-done-missing");
        assert!(
            done_gate(&row).is_ok(),
            "the report claim is valid by itself"
        );
        let error = done_gate_bound(&db, &row).unwrap_err().to_string();
        assert!(error.contains("dispatch gate"), "{error}");
    }

    #[test]
    fn trusted_done_accepts_a_current_head_attestation() {
        let (_repo_dir, db_dir, db, row, root) = trusted_done_fixture("trusted-done-current");
        let log_path = db_dir.path().join("gate.log");
        record_current_gate_attestation(&db, &row, &root, &log_path);
        let status = git_out_allow_empty(&root, &["status", "--porcelain"]).unwrap();
        assert!(status.is_empty(), "fixture worktree is dirty: {status}");
        done_gate_bound(&db, &row).unwrap();
    }

    #[test]
    fn unpublished_reservation_done_is_refused_and_the_row_stays_spawning() {
        let (_dir, db) = db("unpublished-reservation-done-refused");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1841", "/wt/x", "claude"))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();

        let error = set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unpublished reservation"));
        assert_eq!(set_status_error_kind(&error), Some("missing_evidence"));
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Spawning
        );
    }

    #[test]
    fn unpublished_reservation_refusal_applies_to_a_blank_session() {
        let (_dir, db) = db("unpublished-reservation-blank-session");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1841-BLANK", "/wt/x", "claude"))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        let mut row = db.get_dispatch(id).unwrap().unwrap();
        row.session_id = Some("  ".into());

        let error = done_gate_bound(&db, &row).unwrap_err();
        assert!(error.to_string().contains("unpublished reservation"));
    }

    #[test]
    fn dispatch_kind_stage_row_without_identity_is_refused_by_the_done_gate() {
        let (_dir, db) = db("dispatch-kind-stage-identity");
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                artifact_path: Some("a.md"),
                ..NewDispatch::new("linear:THE-241-KIND", "/wt/x", "claude")
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let mut row = db.get_dispatch(id).unwrap().unwrap();
        row.stage = None;
        row.artifact_path = None;

        let error = done_gate_bound(&db, &row).unwrap_err();
        assert!(error.to_string().contains("typed pipeline row"));
    }

    #[test]
    fn dispatch_kind_plain_row_completes_through_the_done_gate() {
        let (_dir, db) = db("dispatch-kind-plain-done");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-241-PLAIN", "/wt/x", "claude"))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        done_gate_bound(&db, &row).unwrap();
    }

    #[test]
    fn done_fence_write_status_refuses_a_report_filed_after_the_gate() {
        let (_dir, db) = db("done-fence-late-report");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1939-LATE", "/wt/x", "claude"))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let fence = db.done_fence(id).unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        done_gate_bound(&db, &row).unwrap();
        db.set_dispatch_report(id, "late report").unwrap();

        let err = write_status(
            &db,
            id,
            (AgentDispatchStatus::Running, AgentDispatchStatus::Done),
            fence.as_ref(),
            None,
            LeadProof::Unbound,
        )
        .unwrap_err();
        assert_eq!(set_status_error_kind(&err), Some("stale"));
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
    }

    #[test]
    fn done_fence_missing_row_refuses_instead_of_writing_unfenced() {
        let (_dir, db) = db("done-fence-missing");
        let err = set_status_on_led(
            &db,
            9_999,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap_err();
        assert!(
            err.downcast_ref::<thegn_core::db::MissingDispatch>()
                .is_some()
        );
    }

    #[test]
    fn done_fence_write_status_without_a_fence_is_unchanged() {
        let (_dir, db) = db("done-fence-none");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1939-NONE", "/wt/x", "claude"))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        write_status(
            &db,
            id,
            (AgentDispatchStatus::Running, AgentDispatchStatus::Done),
            None,
            None,
            LeadProof::Unbound,
        )
        .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn published_spawning_reservation_may_be_marked_done() {
        let (_dir, db) = db("published-spawning-reservation-done");
        let id = db
            .put_agent_dispatch(NewDispatch::new(
                "linear:THE-1841-PUBLISHED",
                "/wt/x",
                "claude",
            ))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        assert!(db.bind_dispatch_session(id, "s-1").unwrap());

        set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn forced_done_overrides_the_unpublished_reservation_refusal() {
        let (_dir, db) = db("forced-done-unpublished-reservation");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1841-FORCE", "/wt/x", "claude"))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();

        set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            true,
            Some("operator confirmed"),
            LeadProof::Unbound,
            true,
        )
        .unwrap();
        assert!(db.dispatch_override(id).unwrap().is_some());
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn running_row_done_is_not_affected_by_the_reservation_check() {
        let (_dir, db) = db("running-row-done-without-session");
        let id = db
            .put_agent_dispatch(NewDispatch::new(
                "linear:THE-1841-RUNNING",
                "/wt/x",
                "claude",
            ))
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();

        set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn done_gate_cli_refuses_a_stage_row_with_a_blank_artifact_path() {
        let (_db_dir, db) = db("done-gate-cli-blank-artifact");
        let (_repo_dir, root) = git_repo("done-gate-cli-blank-artifact");
        let row = row_in(&root, Some("   "));

        let err = done_gate_bound(&db, &row).unwrap_err();
        assert_eq!(set_status_error_kind(&err), Some("missing_evidence"));
        assert!(err.to_string().contains("no artifact path"));
    }

    #[test]
    fn done_gate_cli_refuses_an_artifact_row_with_a_blank_report() {
        let (_repo_dir, _db_dir, db, mut row, _root) =
            trusted_done_fixture("done-gate-cli-blank-report");
        row.report = Some("   ".into());

        let err = done_gate_bound(&db, &row).unwrap_err();
        assert_eq!(set_status_error_kind(&err), Some("missing_evidence"));
        assert!(err.to_string().contains("but no report"));
    }

    #[test]
    fn done_gate_cli_plain_row_with_blank_artifact_still_completes() {
        let (_db_dir, db) = db("done-gate-cli-plain-blank-artifact");
        let id = db
            .put_agent_dispatch(NewDispatch::new("linear:THE-1881-PLAIN", "/wt/x", "claude"))
            .unwrap();
        assert_eq!(
            db.publish_dispatch_run(id, "plain-session", "  ").unwrap(),
            thegn_core::issue::DispatchRunPublishOutcome::Published
        );
        assert_eq!(
            db.get_dispatch(id)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some("  ")
        );
        set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn done_gate_cli_stage_reservation_stays_refused_through_the_publish_window() {
        let (_repo_dir, root) = git_repo("done-gate-cli-publish-window");
        let (_db_dir, db) = db("done-gate-cli-publish-window");
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage: Some("code"),
                artifact_path: None,
                ..NewDispatch::new("linear:THE-1881-RACE", root.to_str().unwrap(), "coder")
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();

        let before_publish = set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap_err();
        assert_eq!(
            set_status_error_kind(&before_publish),
            Some("missing_evidence")
        );
        assert!(
            before_publish
                .to_string()
                .contains("unpublished reservation")
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Spawning
        );

        // Pause at the claim -> publish boundary, then attempt completion before
        // the worker has created and committed its artifact.
        let artifact = pipeline_run::artifact_path("linear:THE-1881-RACE", "code", id);
        assert_eq!(
            db.publish_dispatch_run(id, "race-session", &artifact)
                .unwrap(),
            thegn_core::issue::DispatchRunPublishOutcome::Published
        );
        let after_publish = set_status_on_led(
            &db,
            id,
            AgentDispatchStatus::Done,
            false,
            None,
            LeadProof::Unbound,
            true,
        )
        .unwrap_err();
        assert_eq!(
            set_status_error_kind(&after_publish),
            Some("missing_evidence")
        );
        assert_ne!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn trusted_reap_needs_decision_without_attestation() {
        let (_repo_dir, _db_dir, _db, mut row, _root) =
            trusted_done_fixture("trusted-reap-missing");
        row.exit_code = Some(0);
        let plan = reap_plan_rows(&[row], Some(&[]), &HashMap::new());
        assert!(matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::NeedsDecision { why } if why.contains("dispatch gate")
        ));
        assert!(!matches!(
            &plan[0].verdict,
            pipeline_reap::ReapVerdict::CloseDone
        ));
    }

    /// A trusted fixture whose worker exited: every fact the reap policy reads
    /// says `CloseDone`.
    fn exited_trusted_close_done_fixture(
        name: &str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Db,
        AgentDispatch,
        std::path::PathBuf,
    ) {
        let (repo_dir, db_dir, db, row, root) = trusted_done_fixture(name);
        let log_path = db_dir.path().join("gate.log");
        record_current_gate_attestation(&db, &row, &root, &log_path);
        let run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(0)).unwrap();
        let row = db.get_dispatch(row.id).unwrap().unwrap();
        (repo_dir, db_dir, db, row, root)
    }

    #[test]
    fn reap_closes_a_trusted_exited_row_done() {
        let (_repo_dir, _db_dir, db, row, _root) =
            exited_trusted_close_done_fixture("reap-close-done-baseline");
        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert_eq!(plan[0].verdict, pipeline_reap::ReapVerdict::CloseDone);
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        assert_eq!(
            db.get_dispatch(row.id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn reap_report_replaced_after_planning_leaves_the_row_running() {
        let (_repo_dir, _db_dir, db, row, _root) =
            exited_trusted_close_done_fixture("reap-report-replaced-after-plan");
        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert_eq!(plan[0].verdict, pipeline_reap::ReapVerdict::CloseDone);

        db.set_dispatch_report(row.id, "FAIL\nreason: changed after planning")
            .unwrap();
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();

        assert_eq!(
            db.get_dispatch(row.id).unwrap().unwrap().status,
            AgentDispatchStatus::Running,
            "a report replacement after planning must fence the close"
        );
    }

    /// THE-3400: `set-status done` refuses a report bound to an older artifact
    /// commit; reap must not auto-close that row `done` either.
    #[test]
    fn reap_does_not_close_a_row_whose_report_binding_is_stale() {
        let (_repo_dir, db_dir, db, row, root) = trusted_done_fixture("reap-stale-binding");
        // The report was filed at the first artifact commit ...
        let first = git_out_allow_empty(&root, &["rev-parse", "HEAD"]).unwrap();
        db.set_dispatch_report_bound(
            row.id,
            "PASS\ngate: just test -- exit 0",
            Some(first.trim()),
        )
        .unwrap();
        // ... and the artifact changed in a later commit, which is attested.
        let artifact = row.artifact_path.clone().unwrap();
        std::fs::write(root.join(&artifact), "# rewritten handoff\n").unwrap();
        assert!(git_ok(&root, &["commit", "-q", "-am", "rewrite artifact"]));
        let log_path = db_dir.path().join("gate.log");
        record_current_gate_attestation(&db, &row, &root, &log_path);
        let run = db.dispatch_run_ref(row.id).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(0)).unwrap();
        let row = db.get_dispatch(row.id).unwrap().unwrap();

        let done_error = done_gate_bound(&db, &row).unwrap_err().to_string();
        assert!(done_error.contains("older or changed"), "{done_error}");

        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert!(
            matches!(
                &plan[0].verdict,
                pipeline_reap::ReapVerdict::NeedsDecision { why } if why.contains("older or changed")
            ),
            "{:?}",
            plan[0].verdict
        );
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        assert_eq!(
            db.get_dispatch(row.id).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
    }

    /// THE-3400: `set-status done` refuses a row whose typed dispatch kind does
    /// not allow a gated close; reap must not auto-close it `done` either.
    #[test]
    fn reap_does_not_close_a_row_whose_dispatch_kind_refuses_done() {
        let (_repo_dir, _db_dir, db, row, _root) =
            exited_trusted_close_done_fixture("reap-kind-refusal");
        let conn = rusqlite::Connection::open(db.file_path().unwrap()).unwrap();
        conn.execute(
            "UPDATE agent_dispatches SET dispatch_kind='bogus' WHERE id=?1",
            rusqlite::params![row.id],
        )
        .unwrap();
        drop(conn);

        let done_error = done_gate_bound(&db, &row).unwrap_err().to_string();
        assert!(done_error.contains("unknown dispatch kind"), "{done_error}");

        let (plan, run_refs, evidence) = reap_plan(&db, Some(&[])).unwrap();
        assert!(
            matches!(
                &plan[0].verdict,
                pipeline_reap::ReapVerdict::NeedsDecision { why } if why.contains("dispatch kind")
            ),
            "{:?}",
            plan[0].verdict
        );
        apply_reap_plan(&db, &plan, &run_refs, &evidence).unwrap();
        assert_eq!(
            db.get_dispatch(row.id).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
    }

    fn poison_terminal_report(path: &std::path::Path, id: i64) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute(
            "UPDATE agent_dispatches SET status='done', report=X'FF' WHERE id=?1",
            rusqlite::params![id],
        )
        .unwrap();
    }

    #[test]
    fn active_readers_status_skips_terminal_history() {
        let (_dir, db) = db("active-readers-status");
        let active = put(
            &db,
            NewDispatch::new("linear:THE-1107", "/wt/active", "coder"),
        )
        .unwrap();
        let terminal = put(
            &db,
            NewDispatch::new("linear:THE-1107", "/wt/done", "coder"),
        )
        .unwrap();
        poison_terminal_report(&db.file_path().unwrap(), terminal.id);

        assert_eq!(active.status, AgentDispatchStatus::Queued);
        assert!(read_status(&db, None, None, false, HistoryPage::default(), true).is_ok());
    }

    #[test]
    fn active_readers_list_active_skips_terminal_history() {
        let (_dir, db) = db("active-readers-list-active");
        let older = put(
            &db,
            NewDispatch::new("linear:THE-1107", "/wt/older", "coder"),
        )
        .unwrap();
        let newer = put(
            &db,
            NewDispatch::new("linear:THE-1107", "/wt/newer", "coder"),
        )
        .unwrap();
        let terminal = put(
            &db,
            NewDispatch::new("linear:THE-1107", "/wt/done", "coder"),
        )
        .unwrap();
        let path = db.file_path().unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE agent_dispatches SET dispatched_at_ms=20 WHERE id=?1",
            rusqlite::params![older.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_dispatches SET dispatched_at_ms=10 WHERE id=?1",
            rusqlite::params![newer.id],
        )
        .unwrap();
        drop(conn);
        poison_terminal_report(&path, terminal.id);

        let (rows, truncated) = list_rows(&db, true, HistoryPage::default()).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [older.id, newer.id]
        );
        assert!(!truncated);
    }

    #[test]
    fn active_readers_wait_any_skips_terminal_history() {
        let (_dir, db) = db("active-readers-wait-any");
        let running = put(
            &db,
            NewDispatch {
                session_id: Some("session-running"),
                ..NewDispatch::new("linear:THE-1107", "/wt/running", "coder")
            },
        )
        .unwrap();
        db.update_dispatch_status(running.id, AgentDispatchStatus::Running)
            .unwrap();
        let terminal = put(
            &db,
            NewDispatch::new("linear:THE-1107", "/wt/done", "coder"),
        )
        .unwrap();
        poison_terminal_report(&db.file_path().unwrap(), terminal.id);

        let rows = wait_rows(&db, None).unwrap();
        let targets = pipeline_run::wait_candidates(&rows, None).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, running.id);
    }

    #[test]
    fn active_readers_chunk_admission_skips_terminal_history() {
        let (_dir, root) = git_repo("active-readers-chunk-admission");
        commit_test_file(&root, "chunk.md", "---\nfiles: [src/shared.rs]\n---\n");
        let wt = root.to_string_lossy().into_owned();
        let (_db_dir, db) = db("active-readers-chunk-db");
        let sibling = put(
            &db,
            NewDispatch {
                chunk_path: Some("chunk.md"),
                ..NewDispatch::new("linear:THE-1107", &wt, "coder")
            },
        )
        .unwrap();
        let terminal = put(
            &db,
            NewDispatch::new("linear:OTHER-ISSUE", "/wt/terminal", "coder"),
        )
        .unwrap();
        poison_terminal_report(&db.file_path().unwrap(), terminal.id);

        let prepared = prepare_chunk_admission(&db, &wt, "linear:THE-1107", "chunk.md").unwrap();
        assert_eq!(prepared.siblings.len(), 1);
        assert_eq!(prepared.siblings[0].row, sibling.id);
    }

    #[test]
    fn active_readers_wait_row_reports_missing_and_inactive_rows() {
        let (_dir, db) = db("active-readers-wait-row-controls");
        let missing_rows = wait_rows(&db, Some(99)).unwrap();
        assert!(matches!(
            pipeline_run::wait_candidates(&missing_rows, Some(99)),
            Err(pipeline_run::WaitSelectError::NoSuchRow(99))
        ));

        let done = put(
            &db,
            NewDispatch::new("linear:THE-1107", "/wt/done", "coder"),
        )
        .unwrap();
        db.update_dispatch_status(done.id, AgentDispatchStatus::Done)
            .unwrap();
        let done_rows = wait_rows(&db, Some(done.id)).unwrap();
        assert!(matches!(
            pipeline_run::wait_candidates(&done_rows, Some(done.id)),
            Err(pipeline_run::WaitSelectError::NotActive(id, _)) if id == done.id
        ));
    }

    #[test]
    fn wait_all_cli_takes_a_comma_list_and_needs_both_flags() {
        use clap::Parser as _;
        let parse = |args: &[&str]| {
            crate::Cli::try_parse_from(["thegn", "dispatch", "wait"].iter().chain(args))
        };
        assert!(parse(&["--rows", "12,13,14", "--all"]).is_ok());
        assert!(parse(&["--rows", "12,13,14", "--all", "--timeout", "5", "--json"]).is_ok());
        // Each flag needs the other, and the join excludes the first-wake forms.
        assert!(parse(&["--rows", "12,13"]).is_err());
        assert!(parse(&["--all", "--timeout", "5"]).is_err());
        assert!(parse(&["--rows", "12", "--all", "--any"]).is_err());
        assert!(parse(&["--rows", "12", "--all", "--row", "12"]).is_err());
        assert!(parse(&["--rows", "12,x", "--all"]).is_err());
    }

    #[test]
    fn wait_all_refuses_an_unknown_row_before_waiting() {
        let (_dir, db) = db("wait-all-unknown-row");
        let running = put(
            &db,
            NewDispatch {
                session_id: Some("session-running"),
                ..NewDispatch::new("linear:THE-3907", "/wt/running", "reviewer")
            },
        )
        .unwrap();
        db.update_dispatch_status(running.id, AgentDispatchStatus::Running)
            .unwrap();
        // Selection is the step before the daemon connect: a refusal here
        // means nothing was waited on.
        let error = join_selection(&db, &[running.id, 999_999]).unwrap_err();
        let message = crate::user_error_message(&error);
        assert!(message.contains("999999"), "{message}");
        assert!(message.contains("does not exist"), "{message}");
    }

    #[test]
    fn wait_all_selects_live_rows_to_await_and_finished_rows_from_the_roster() {
        let (_dir, db) = db("wait-all-selection");
        let running = put(
            &db,
            NewDispatch {
                session_id: Some("session-running"),
                ..NewDispatch::new("linear:THE-3907", "/wt/running", "reviewer")
            },
        )
        .unwrap();
        db.update_dispatch_status(running.id, AgentDispatchStatus::Running)
            .unwrap();
        let failed = put(
            &db,
            NewDispatch {
                session_id: Some("session-failed"),
                ..NewDispatch::new("linear:THE-3907", "/wt/failed", "reviewer")
            },
        )
        .unwrap();
        db.update_dispatch_status(failed.id, AgentDispatchStatus::Failed)
            .unwrap();

        let (rows, live) = join_selection(&db, &[failed.id, running.id, failed.id]).unwrap();
        // Listed order, a repeated row once.
        let ids: Vec<i64> = rows.iter().map(|r| r.target.id).collect();
        assert_eq!(ids, vec![failed.id, running.id]);
        assert!(rows[0].exited, "a finished row needs no wait");
        assert!(!rows[1].exited, "a live row is not exited until its wake");
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].target.id, running.id);
        assert_eq!(live[0].target.session_id, "session-running");
        assert_eq!(join_running(&rows), vec![running.id]);
    }

    fn join_row(id: i64, exited: bool, exit_code: Option<i64>) -> JoinRow {
        JoinRow {
            target: WaitTarget {
                id,
                session_id: format!("s{id}"),
                stage: Some("review".into()),
                issue_id: "linear:THE-3907".into(),
            },
            exited,
            exit_code,
            gone: false,
            handoff: None,
            report: None,
            artifact: None,
        }
    }

    #[test]
    fn wait_all_json_lists_every_rows_exit_status() {
        let rows = vec![
            join_row(12, true, Some(0)),
            join_row(13, true, Some(3)),
            join_row(14, true, None),
        ];
        let v = join_json(&rows);
        assert_eq!(v["matched"], true);
        assert_eq!(v["all"], true);
        assert_eq!(v["running"], serde_json::json!([]));
        let listed = v["rows"].as_array().unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0]["row"], 12);
        assert_eq!(listed[0]["exit_code"], 0);
        assert_eq!(listed[0]["session"], "s12");
        assert_eq!(listed[1]["exit_code"], 3);
        assert!(listed[2]["exit_code"].is_null());
        assert!(listed.iter().all(|r| r["exited"] == true));
        assert_eq!(
            join_human(&rows),
            vec![
                "dispatch 12 (review) exited 0",
                "dispatch 13 (review) exited 3",
                "dispatch 14 (review) exited ?",
            ]
        );
    }

    #[test]
    fn wait_all_timeout_lists_the_rows_still_running() {
        let rows = vec![
            join_row(12, true, Some(0)),
            join_row(13, false, None),
            join_row(14, false, None),
        ];
        let v = join_json(&rows);
        // Not matched is what sends the verb to exit 2.
        assert_eq!(v["matched"], false);
        assert_eq!(v["running"], serde_json::json!([13, 14]));
        assert_eq!(v["rows"][0]["exited"], true);
        assert_eq!(v["rows"][1]["exited"], false);
        assert_eq!(join_running(&rows), vec![13, 14]);
        let human = join_human(&rows);
        assert_eq!(human[1], "dispatch 13 (review) still running");
        assert_eq!(
            human.last().unwrap(),
            "timeout waiting on dispatch rows still running: 13, 14"
        );
    }

    #[test]
    fn wait_all_reports_a_reaped_session_with_its_handoff() {
        let mut gone = join_row(12, true, None);
        gone.gone = true;
        gone.handoff = Some(pipeline_run::HandoffOutcome::Absent);
        let v = join_json(&[gone.clone()]);
        assert_eq!(v["matched"], true);
        assert_eq!(v["rows"][0]["gone"], true);
        assert_eq!(v["rows"][0]["handoff_present"], false);
        assert!(join_human(&[gone])[0].contains("session is gone"));
    }

    #[test]
    fn active_readers_list_without_active_still_reads_history() {
        let (_dir, db) = db("active-readers-list-history-control");
        let terminal = put(
            &db,
            NewDispatch::new("linear:THE-1107", "/wt/done", "coder"),
        )
        .unwrap();
        poison_terminal_report(&db.file_path().unwrap(), terminal.id);

        assert!(list_rows(&db, false, HistoryPage::default()).is_err());
    }

    #[test]
    fn lead_lease_flags_parse_for_claim_set_status_and_session_open() {
        use clap::Parser as _;
        for args in [
            vec![
                "thegn",
                "dispatch",
                "claim",
                "linear:X-1",
                "/wt",
                "coder",
                "--stage",
                "code",
                "--lease",
                "n",
                "--owner",
                "o",
                "--lease-gen",
                "1",
            ],
            vec![
                "thegn",
                "dispatch",
                "set-status",
                "1",
                "done",
                "--lease",
                "n",
                "--owner",
                "o",
                "--lease-gen",
                "1",
            ],
            vec![
                "thegn",
                "dispatch",
                "set-status",
                "1",
                "failed",
                "--admin",
                "--why",
                "x",
            ],
            vec![
                "thegn",
                "session",
                "open",
                "--stage",
                "code",
                "--issue",
                "linear:X-1",
                "--worktree",
                "/wt",
                "--lease",
                "n",
                "--owner",
                "o",
                "--lease-gen",
                "1",
            ],
        ] {
            assert!(crate::Cli::try_parse_from(args).is_ok());
        }
        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "dispatch",
                "claim",
                "linear:X-1",
                "/wt",
                "coder",
                "--stage",
                "code",
                "--lease",
                "n"
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "dispatch",
                "set-status",
                "1",
                "failed",
                "--admin"
            ])
            .is_err()
        );
    }

    #[test]
    fn lead_lease_conflict_has_its_own_error_kind() {
        let error = anyhow::Error::new(thegn_core::db::LeadLeaseConflict::Required {
            lease: "repo:issue".into(),
        });
        assert_eq!(set_status_error_kind(&error), Some("lead_lease"));
    }

    #[test]
    fn lead_lease_put_cli_parses_lease_owner_and_admin() {
        use clap::Parser as _;
        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "dispatch",
                "put",
                "linear:X",
                "/w",
                "a",
                "--lease",
                "l",
                "--owner",
                "o",
                "--lease-gen",
                "1"
            ])
            .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thegn", "dispatch", "put", "linear:X", "/w", "a", "--lease", "l"
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thegn", "dispatch", "put", "linear:X", "/w", "a", "--admin"
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "thegn", "dispatch", "put", "linear:X", "/w", "a", "--admin", "--why", "manual"
            ])
            .is_ok()
        );
    }

    #[test]
    fn lease_gen_cli_requires_a_lease_and_a_positive_generation() {
        use clap::Parser as _;

        let commands = [
            vec!["thegn", "dispatch", "put", "linear:X", "/w", "a"],
            vec![
                "thegn", "dispatch", "claim", "linear:X", "/w", "a", "--stage", "s",
            ],
            vec!["thegn", "dispatch", "set-status", "1", "done"],
        ];
        for base_argv in commands {
            let mut valid = base_argv.clone();
            valid.extend(["--lease", "l", "--owner", "o", "--lease-gen", "3"]);
            assert!(
                crate::Cli::try_parse_from(&valid).is_ok(),
                "{}",
                valid.join(" ")
            );

            let mut missing_lease = base_argv.clone();
            missing_lease.extend(["--lease-gen", "3"]);
            assert!(
                crate::Cli::try_parse_from(&missing_lease).is_err(),
                "{}",
                missing_lease.join(" ")
            );

            let mut zero = base_argv.clone();
            zero.extend(["--lease", "l", "--owner", "o", "--lease-gen", "0"]);
            let zero_error = match crate::Cli::try_parse_from(&zero) {
                Err(error) => error,
                Ok(_) => panic!("zero lease generation was accepted: {}", zero.join(" ")),
            };
            assert_eq!(
                zero_error.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{}",
                zero.join(" ")
            );

            let mut negative = base_argv;
            negative.extend(["--lease", "l", "--owner", "o", "--lease-gen=-1"]);
            assert!(
                crate::Cli::try_parse_from(&negative).is_err(),
                "{}",
                negative.join(" ")
            );
        }
    }

    #[test]
    fn lease_gen_builds_a_fenced_proof() {
        assert_eq!(
            lead_proof(Some("l"), Some("o"), false, None, Some(7)),
            LeadProof::Fenced {
                name: "l",
                owner: "o",
                generation: 7,
            }
        );
        assert_eq!(
            lead_proof(Some("l"), Some("o"), false, None, None),
            LeadProof::Lease {
                name: "l",
                owner: "o",
            }
        );
        assert_eq!(
            lead_proof(Some("l"), Some("o"), true, Some("manual"), Some(7)),
            LeadProof::Admin { why: "manual" }
        );
    }

    #[test]
    fn lease_without_gen_is_refused_at_parse() {
        use clap::Parser as _;

        let commands = [
            vec!["thegn", "dispatch", "put", "linear:X", "/w", "a"],
            vec![
                "thegn", "dispatch", "claim", "linear:X", "/w", "a", "--stage", "s",
            ],
            vec!["thegn", "dispatch", "set-status", "1", "done"],
            vec![
                "thegn",
                "session",
                "open",
                "--stage",
                "code",
                "--issue",
                "linear:X",
                "--worktree",
                "/w",
            ],
            vec!["thegn", "session", "open", "--resume-work", "5"],
        ];

        for (index, base_argv) in commands.iter().enumerate() {
            let mut missing_generation = (*base_argv).clone();
            missing_generation.extend(["--lease", "l", "--owner", "o"]);
            let error = match crate::Cli::try_parse_from(&missing_generation) {
                Err(error) => error,
                Ok(_) => panic!(
                    "lease without generation was accepted: {}",
                    missing_generation.join(" ")
                ),
            };
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{}",
                missing_generation.join(" ")
            );
            assert!(error.to_string().contains("--lease-gen"), "{}", error);

            let mut complete = (*base_argv).clone();
            complete.extend(["--lease", "l", "--owner", "o", "--lease-gen", "3"]);
            assert!(
                crate::Cli::try_parse_from(&complete).is_ok(),
                "{}",
                complete.join(" ")
            );

            let mut missing_owner = (*base_argv).clone();
            missing_owner.extend(["--lease", "l", "--lease-gen", "3"]);
            assert!(
                crate::Cli::try_parse_from(&missing_owner).is_err(),
                "{}",
                missing_owner.join(" ")
            );

            if index < 3 {
                let mut admin = (*base_argv).clone();
                admin.extend(["--admin", "--why", "manual"]);
                assert!(
                    crate::Cli::try_parse_from(&admin).is_ok(),
                    "{}",
                    admin.join(" ")
                );
            }
        }
    }

    #[test]
    fn lease_gen_stale_generation_refuses_a_claim_and_writes_nothing() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:X";
        let g1 = db
            .acquire_pipeline_lease_fenced(lease, "lead-a", thegn_core::db::MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        db.release_pipeline_lease_row(lease, "lead-a").unwrap();
        let g2 = db
            .acquire_pipeline_lease_fenced(lease, "lead-a", thegn_core::db::MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(g2 > g1);

        let stale = match db.claim_dispatch_admitted_led(
            NewDispatch::new("linear:X", "/wt/a", "coder"),
            2,
            None,
            None,
            None,
            lead_proof(Some(lease), Some("lead-a"), false, None, Some(g1)),
        ) {
            Err(error) => error,
            Ok(_) => panic!("stale generation unexpectedly admitted the claim"),
        };
        assert!(matches!(
            stale.downcast_ref::<thegn_core::db::LeadLeaseConflict>(),
            Some(thegn_core::db::LeadLeaseConflict::StaleGeneration {
                presented,
                current,
                ..
            }) if *presented == g1 && *current == g2
        ));
        assert_eq!(set_status_error_kind(&stale), Some("lead_lease"));
        assert!(db.list_dispatches().unwrap().is_empty());

        let current = db
            .claim_dispatch_admitted_led(
                NewDispatch::new("linear:X", "/wt/a", "coder"),
                2,
                None,
                None,
                None,
                lead_proof(Some(lease), Some("lead-a"), false, None, Some(g2)),
            )
            .unwrap();
        assert!(current.is_ok());
    }

    #[test]
    fn dispatch_identity_canonicalizes_redundant_worktree_spelling() {
        let (_dir, root) = git_repo("idwt");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let spelling = root.join("sub").join("..");
        let (issue, worktree) =
            dispatch_identity(" LINEAR:THE-74", spelling.to_str().unwrap()).unwrap();
        assert_eq!(issue, "linear:THE-74");
        assert_eq!(
            std::path::PathBuf::from(worktree),
            std::fs::canonicalize(root).unwrap()
        );
    }

    #[test]
    #[cfg(unix)]
    fn dispatch_identity_rejects_non_utf8_canonical_worktree_path() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir
            .path()
            .join(OsString::from_vec(b"non-utf8-\xff".to_vec()));
        std::fs::create_dir_all(&repo).unwrap();
        assert!(git_ok(&repo, &["init", "-q"]), "git init");
        assert!(git_ok(&repo, &["config", "user.email", "t@t"]));
        assert!(git_ok(&repo, &["config", "user.name", "t"]));
        assert!(git_ok(&repo, &["config", "commit.gpgsign", "false"]));
        assert!(git_ok(
            &repo,
            &["commit", "--allow-empty", "-q", "-m", "init"]
        ));
        let alias = dir.path().join("utf8-alias");
        std::os::unix::fs::symlink(&repo, &alias).unwrap();

        let error = dispatch_identity("linear:X-1", alias.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains("UTF-8"), "{error}");
    }

    #[test]
    fn dispatch_identity_refuses_missing_and_subdirectory_worktrees() {
        let (_dir, root) = git_repo("idwt-refuse");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let missing = root.join("missing");
        let missing_error = dispatch_identity("linear:X-1", missing.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            missing_error.contains(&missing.display().to_string()),
            "{missing_error}"
        );
        let subdirectory = root.join("sub");
        let subdirectory_error = dispatch_identity("linear:X-1", subdirectory.to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            subdirectory_error.contains(&subdirectory.display().to_string()),
            "{subdirectory_error}"
        );
    }

    #[test]
    fn put_entry_refuses_force_reason_without_chunk_without_writing_a_row() {
        let _capability = thegn_core::testenv::EnvGuard::unset(&[DISPATCH_CAPABILITY_ENV]);
        let (_repo_dir, root) = git_repo("put-force-reason-without-chunk");
        let (_db_dir, db) = db("put-force-reason-without-chunk");
        let error = run_with_db(
            &Config::default(),
            Action::Put {
                issue_id: "linear:THE-3400".into(),
                worktree_path: root.to_str().unwrap().to_owned(),
                agent_name: "worker".into(),
                stage: None,
                parent: None,
                session: None,
                artifact: None,
                chunk: None,
                force: false,
                force_reason: Some("reviewed".into()),
                lease: None,
                owner: None,
                lease_gen: None,
                admin: false,
                why: None,
                json: false,
            },
            Some(&db),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("--force-reason"), "{error}");
        assert!(error.contains("--chunk"), "{error}");
        assert!(db.list_dispatches().unwrap().is_empty());

        let error = check_put_force_flags(false, true, Some("reviewed"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("--force"), "{error}");
        check_put_force_flags(false, false, None).unwrap();
        check_put_force_flags(true, true, Some("reviewed")).unwrap();
        check_put_force_flags(true, false, None).unwrap();
        assert!(check_put_force_flags(true, true, None).is_err());
        assert!(check_put_force_flags(true, true, Some("  ")).is_err());
        assert!(check_put_force_flags(true, false, Some("reviewed")).is_err());
    }

    #[test]
    fn history_page_list_reads_only_the_newest_page() {
        let (_dir, db) = db("history-page-list");
        for index in 0..3 {
            put(
                &db,
                NewDispatch::new(
                    &format!("linear:PAGE-{index}"),
                    "/wt/history-page-list",
                    "codex",
                ),
            )
            .unwrap();
        }
        let expected = db
            .list_dispatches()
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>();
        let (newest, truncated) = list_rows(
            &db,
            false,
            HistoryPage {
                limit: 2,
                before: None,
            },
        )
        .unwrap();
        assert!(truncated);
        assert_eq!(
            newest.iter().map(|row| row.id).collect::<Vec<_>>(),
            expected[..2]
        );
        let (older, truncated) = list_rows(
            &db,
            false,
            HistoryPage {
                limit: 2,
                before: newest.last().map(|row| row.id),
            },
        )
        .unwrap();
        assert!(!truncated);
        assert_eq!(
            older.iter().map(|row| row.id).collect::<Vec<_>>(),
            expected[2..]
        );
    }

    #[test]
    fn history_page_flags_parse_only_for_history_modes() {
        use clap::Parser as _;

        for args in [
            vec![
                "thegn", "dispatch", "list", "--limit", "10", "--before", "3",
            ],
            vec!["thegn", "dispatch", "status", "--all", "--limit", "5"],
        ] {
            assert!(crate::Cli::try_parse_from(args).is_ok());
        }
        for args in [
            vec!["thegn", "dispatch", "list", "--active", "--limit", "2"],
            vec!["thegn", "dispatch", "status", "--limit", "2"],
            vec!["thegn", "dispatch", "status", "4", "--all", "--before", "1"],
            vec!["thegn", "dispatch", "list", "--limit", "0"],
            vec!["thegn", "dispatch", "list", "--limit", "4097"],
        ] {
            assert!(crate::Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn history_page_limits_match_the_roster_constants() {
        assert_eq!(Db::ROSTER_HISTORY_LIMIT, 2048);
        assert_eq!(Db::ROSTER_ACTIVE_LIMIT, 4096);
        assert_eq!(HistoryPage::default().limit, Db::ROSTER_HISTORY_LIMIT);
    }

    #[test]
    fn verify_completion_requires_trusted_gate_for_pipeline_artifacts() {
        use thegn_core::pipeline_gate_attest::TrustedGate;

        // The worker report parser accepts this command/result-shaped claim.
        // It is useful as a claim, but only the trusted runner can make the
        // completion verdict pass.
        let claim = "verdict: PASS\ngate: just quick -- exit 0";
        assert_eq!(
            pipeline_report::verdict_of(Some(claim)),
            pipeline_report::Verdict::Pass
        );
        assert!(pipeline_report::gate_evidence(claim).is_some());
        let report = || {
            pipeline_run::verify_report(&pipeline_run::VerifyFacts {
                stage: Some("code".into()),
                artifact: Some("artifact.md".into()),
                artifact_identity: pipeline_run::ArtifactIdentity::Canonical,
                artifact_empty: false,
                artifact_content: pipeline_run::ArtifactContent::Valid,
                exists: true,
                tracked: true,
                artifact_probe_unknown: false,
                artifact_snapshot_moved: false,
                dirty: false,
                worktree_state: Some(pipeline_run::WorktreeState::Clean),
                report_present: true,
                report_verdict: pipeline_report::verdict_of(Some(claim)),
                report_gate_valid: pipeline_report::gate_evidence(claim).is_some(),
                report_commit_binding: pipeline_run::ReportCommitBinding::Bound,
            })
        };

        let mut missing = report();
        assert!(
            missing.ok,
            "the core layer should preserve the worker claim"
        );
        apply_trusted_gate_verdict(42, &mut missing, &TrustedGate::Missing);
        assert!(!missing.ok);
        assert!(missing.reasons[0].contains("no trusted gate attestation"));
        assert_eq!(
            missing.refusals,
            [pipeline_run::VerifyRefusal::TrustedGateUnproven]
        );

        let mut satisfied = report();
        apply_trusted_gate_verdict(
            42,
            &mut satisfied,
            &TrustedGate::Satisfied { attestation_id: 7 },
        );
        assert!(satisfied.ok);
        assert!(satisfied.reasons.is_empty());

        let mut plain = report();
        plain.artifact = None;
        apply_trusted_gate_verdict(42, &mut plain, &TrustedGate::Missing);
        assert!(plain.ok);
    }

    #[test]
    fn history_cursor_hint_names_the_row_count_and_the_oldest_row_id() {
        // Regression: the hint printed the oldest row id as the row count and
        // the row count as the `--before` cursor, so a supervisor following
        // the documented cursor paged from the wrong row.
        let root = std::path::Path::new("/tmp");
        let rows: Vec<AgentDispatch> = [912, 905, 870]
            .into_iter()
            .map(|id| AgentDispatch {
                id,
                ..row_in(root, None)
            })
            .collect();
        let hint = history_cursor_hint("dispatch list", &rows).unwrap();
        assert_eq!(
            hint,
            "dispatch list shows the newest 3 rows of this page; older rows: `thegn dispatch list --before 870`"
        );
        let hint = history_cursor_hint("dispatch status --all", &rows).unwrap();
        assert!(
            hint.ends_with("`thegn dispatch status --all --before 870`"),
            "{hint}"
        );
        assert_eq!(history_cursor_hint("dispatch list", &[]), None);
    }

    #[test]
    fn truncated_active_list_warns_without_history_hint_in_human_and_json() {
        let root = std::path::Path::new("/tmp");
        let rows = vec![row_in(root, None)];

        for mode in ["human", "JSON"] {
            assert_eq!(
                bounded_rows_truncation_warning("dispatch list --active shows"),
                format!(
                    "dispatch list --active shows only the oldest {} active rows",
                    Db::ROSTER_ACTIVE_LIMIT
                ),
                "the active-row truncation warning must remain on stderr in {mode} mode"
            );
            assert_eq!(
                list_history_cursor_hint(true, true, &rows),
                None,
                "active-list truncation must not suggest --before in {mode} mode"
            );
        }
    }

    #[test]
    fn reap_no_daemon_note_is_one_clean_sentence() {
        // Regression: an escaped `\\` before the line break printed a literal
        // backslash and the next line's indentation into the human output.
        assert!(!REAP_NO_DAEMON_NOTE.contains('\\'), "{REAP_NO_DAEMON_NOTE}");
        assert!(!REAP_NO_DAEMON_NOTE.contains('\n'), "{REAP_NO_DAEMON_NOTE}");
        assert!(!REAP_NO_DAEMON_NOTE.contains("  "), "{REAP_NO_DAEMON_NOTE}");
        assert!(REAP_NO_DAEMON_NOTE.contains("stay unknown."));
    }

    #[test]
    fn local_wait_deadline_is_a_timeout_answer_not_a_control_failure() {
        // Regression: the local `--timeout` timer fires before the daemon's
        // own timer answers `matched: false`, and it was turned into an error
        // that aborted every other target's wait and skipped the documented
        // timeout output.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(bounded_wait(
                1,
                std::future::pending::<anyhow::Result<serde_json::Value>>(),
            ))
            .expect("a local deadline is a timeout answer");
        assert_eq!(
            classify_wait_outcome(Ok(out)).unwrap(),
            (false, None, false),
            "a timed-out target must read as not matched, so other targets keep waiting"
        );
        // A daemon answer inside the deadline passes through unchanged.
        let out = rt
            .block_on(bounded_wait(1_000, async {
                Ok(serde_json::json!({ "matched": true, "exit_code": 0 }))
            }))
            .unwrap();
        assert_eq!(
            classify_wait_outcome(Ok(out)).unwrap(),
            (true, Some(0), false)
        );
        // A control failure still surfaces as an error.
        assert!(
            rt.block_on(bounded_wait(1_000, async { Err(anyhow::anyhow!("boom")) }))
                .is_err()
        );
    }
}
