//! `thegn supervise <action>` — the mechanical half of a `[[pipeline.stages]]`
//! chart, and the window onto it.
//!
//! # What these verbs are for
//!
//! A pipeline chart has no engine: every transition, every compile/test/lint
//! run and every land is dispatched by hand, so the pipeline stalls the moment
//! no supervising agent is watching it. Most of what stalls is not judgement —
//! running a build is a rule, classifying its output is a rule, advancing a
//! lane whose declared preconditions are all met is a rule.
//!
//! [`thegn_core::pipeline_supervise::plan`] is those rules as a pure function.
//! These verbs gather the facts it needs, call it, and print the result.
//!
//! # Read-only, by construction
//!
//! Nothing here applies an action. `plan` prints what the supervisor *would*
//! do and the recorded facts that would authorize each one; `status` groups the
//! same information by what a person needs to do about it. That split is the
//! point: an operator must be able to read the supervisor's behaviour against
//! their own chart, in full, before switching it on — which is also why
//! `[pipeline.supervisor] enabled` defaults to false and these verbs work
//! regardless of it.

use anyhow::{Context as _, Result};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::issue::{AgentDispatch, AgentDispatchStatus};
use thegn_core::outln;
use thegn_core::pipeline_approval::{ApprovalState, lane_state_for};
use thegn_core::pipeline_run::{self, RowLiveness};
use thegn_core::pipeline_supervise::{self, LaneFacts, SuperviseAction, ValidationRecord};
use thegn_core::remote::GitLoc;
use thegn_core::store::WorktreeAuxStore as _;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Print what the supervisor would do about every lane, and the recorded
    /// facts that would authorize each one. Applies nothing.
    ///
    /// This is the audit surface: read it against your own chart before
    /// setting `[pipeline.supervisor] enabled = true`. One line per lane, so a
    /// lane the supervisor decided to leave alone is visible as such rather
    /// than silently absent.
    Plan {
        /// Only lanes for this issue (`"<provider>:<key>"`, e.g.
        /// `linear:THE-407`). Any spelling of the issue id matches (prefixed
        /// or not, any case); different providers stay distinct.
        #[arg(long)]
        issue: Option<String>,
        /// Include lanes whose row has reached a terminal status. Off by
        /// default: a closed row is normally finished business.
        #[arg(long)]
        all: bool,
        /// Rows per roster page with --all (newest first; default 2048, at most 4096).
        #[arg(long, requires = "all", value_parser = clap::value_parser!(u64).range(1..=4096))]
        limit: Option<u64>,
        /// With --all: show rows older than this row id (the cursor a truncated page prints).
        #[arg(long, requires = "all")]
        before: Option<i64>,
        /// Emit the plan as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The lane digest, grouped by what it needs from you: decisions first,
    /// then findings, then what is simply in flight.
    Status {
        /// Only lanes for this issue. Any spelling of the issue id matches
        /// (prefixed or not, any case); different providers stay distinct.
        #[arg(long)]
        issue: Option<String>,
        /// Include lanes whose row has reached a terminal status.
        #[arg(long)]
        all: bool,
        /// Rows per roster page with --all (newest first; default 2048, at most 4096).
        #[arg(long, requires = "all", value_parser = clap::value_parser!(u64).range(1..=4096))]
        limit: Option<u64>,
        /// With --all: show rows older than this row id (the cursor a truncated page prints).
        #[arg(long, requires = "all")]
        before: Option<i64>,
        /// Emit as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The validation runs recorded for a lane: which task, against which
    /// commit, what it established, and the capped digest of its output.
    Validations {
        /// A roster row id (see `thegn dispatch list`). Omit for every row
        /// carrying a recorded validation.
        #[arg(long)]
        row: Option<i64>,
        /// Print each result's stored output digest, not just its class.
        #[arg(long)]
        digest: bool,
        /// Emit as JSON.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Plan {
            issue,
            all,
            limit,
            before,
            json,
        } => plan(
            cfg,
            issue.as_deref(),
            all,
            RosterPage::from_args(limit, before)?,
            json,
        ),
        Action::Status {
            issue,
            all,
            limit,
            before,
            json,
        } => status(
            cfg,
            issue.as_deref(),
            all,
            RosterPage::from_args(limit, before)?,
            json,
        ),
        Action::Validations { row, digest, json } => validations(row, digest, json),
    }
}

// --- fact gathering ---------------------------------------------------------

/// One lane's facts plus the row they were gathered from, so the printers can
/// name the issue and worktree without a second lookup. Shared with the
/// daemon stage executor (b155), which plans one issue at a time.
pub(crate) struct Lane {
    pub(crate) row: AgentDispatch,
    pub(crate) facts: LaneFacts,
    pub(crate) approval: ApprovalState,
}

type GatheredRows = (Vec<AgentDispatch>, BTreeMap<i64, Vec<String>>, bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RosterPage {
    limit: usize,
    before: Option<i64>,
}

impl Default for RosterPage {
    fn default() -> Self {
        Self {
            limit: Db::ROSTER_HISTORY_LIMIT,
            before: None,
        }
    }
}

impl RosterPage {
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

/// Join the roster, git, and the two supervisor ledgers into the facts the
/// planner consumes.
///
/// Every git read is per-row and cheap (`rev-parse`, `merge-base
/// --is-ancestor`); the expensive question — does this build? — is never asked
/// here, because answering it is an *action* the planner has to authorize
/// first.
fn gather(
    cfg: &Config,
    db: &Db,
    issue: Option<&str>,
    all: bool,
    page: RosterPage,
    now_ms: i64,
) -> Result<Vec<Lane>> {
    let (rows, children, truncated) = gather_rows(
        db,
        all,
        Db::ROSTER_ACTIVE_LIMIT,
        Db::ROSTER_HISTORY_LIMIT,
        page,
    )?;
    let last_id = rows.last().map(|row| row.id);
    if all
        && truncated
        && let Some(last_id) = last_id
    {
        thegn_core::msg::warn(&format!(
            "supervise --all shows the newest {} roster rows; older rows: rerun with `--all --before {}`",
            page.limit, last_id
        ));
    } else if !all && truncated {
        thegn_core::msg::warn(&format!(
            "supervise roster was truncated at {} active rows and {} newest done rows; use --all to page through the whole roster",
            Db::ROSTER_ACTIVE_LIMIT,
            Db::ROSTER_HISTORY_LIMIT,
        ));
    }
    // Propagated, NOT swallowed. Every other read here fails safe — an
    // unreadable validation set looks unvalidated (=> validate), an unreadable
    // approval looks absent (=> escalate) — but defaulting the merge queue to
    // EMPTY means "not enqueued", which is the one direction that PERMITS a
    // mutation. Harmless while nothing applies; a double-enqueue once it does.
    let queued: Vec<String> = db
        .list_merge_queue()
        .context("cannot read the merge queue; refusing to plan rather than risk a second enqueue")?
        .into_iter()
        .filter(|q| !q.status.eq_ignore_ascii_case("landed"))
        .map(|q| q.worktree)
        .collect();

    let mut git_cache: BTreeMap<String, WorktreeGit> = BTreeMap::new();
    let mut out = Vec::new();
    for row in rows {
        let Some(stage) = row.stage.clone() else {
            // Not a pipeline dispatch — the supervisor has no chart for it.
            continue;
        };
        if !issue_selected(&row.issue_id, issue) {
            continue;
        }
        if !all
            && !row.status.is_active()
            && row.status != thegn_core::issue::AgentDispatchStatus::Done
        {
            continue;
        }
        // Several rows of one lane share a worktree (a stage per row), so the
        // two git questions are asked per WORKTREE, not per row: on the live
        // roster that is 678 rows across a few dozen worktrees, and the naive
        // form spawned 1356 processes for a read-only listing.
        let git = match git_cache.get(&row.worktree_path) {
            Some(cached) => cached.clone(),
            None => {
                let facts = worktree_git_facts(cfg, Path::new(&row.worktree_path));
                git_cache.insert(row.worktree_path.clone(), facts.clone());
                facts
            }
        };
        let head_sha = git.head_sha;
        let verify = crate::cmd::dispatch::verify_facts(&row);
        let facts = LaneFacts {
            row: row.id,
            issue_id: row.issue_id.clone(),
            stage: stage.clone(),
            status: row.status,
            // The contract of `worker_live`: unknown maps to `true`. Parked
            // rows free a stage slot but still need the exit-stamp safety rule.
            worker_live: match pipeline_run::row_liveness(&row, now_ms) {
                RowLiveness::Live => true,
                // Parked frees the stage slot, but an absent exit stamp still
                // means "a worker may be writing here" (LaneFacts contract).
                RowLiveness::Parked => row.exit_code.is_none() && row.exited_at_ms.is_none(),
                RowLiveness::ExitedUnverified { .. } | RowLiveness::Closed => false,
            },
            merged_into_target: git.merged_into_target,
            merge_ancestry_unknown: git.ancestry_unknown,
            enqueued: queued.iter().any(|w| w == &row.worktree_path),
            artifact_tracked: verify.tracked,
            worktree_unknown: worktree_snapshot_unknown(verify.worktree_state.as_ref()),
            // Both halves, matching the done-gate this requirement's
            // documentation claims to mirror: a report that is merely PRESENT
            // but carries an unsupported PASS claim does not satisfy the gate,
            // and must not satisfy `parent_report` either.
            report_present: verify.report_present && verify.report_gate_valid,
            // best-effort: both fail SAFE. No validations reads as unvalidated
            // (the lane is then validated, not advanced); no approval reads as
            // absent (the lane is then escalated, not advanced). Neither can
            // turn a read failure into permission to act.
            validations: db.validations_for_dispatch(row.id).unwrap_or_default(),
            approval: db.latest_approval(&row.issue_id, &stage).unwrap_or(None),
            child_stages: children.get(&row.id).cloned().unwrap_or_default(),
            head_sha: head_sha.clone(),
        };
        let approval = lane_state_for(
            facts.approval.as_ref(),
            &head_sha,
            now_ms,
            cfg.pipeline.supervisor.approval_ttl_secs,
        );
        out.push(Lane {
            row,
            facts,
            approval,
        });
    }
    Ok(out)
}

fn worktree_snapshot_unknown(state: Option<&pipeline_run::WorktreeState>) -> bool {
    matches!(state, Some(pipeline_run::WorktreeState::Unknown))
}

fn issue_selected(row_issue: &str, want: Option<&str>) -> bool {
    want.is_none_or(|want| thegn_core::pipeline_identity::same_issue(row_issue, want))
}

fn gather_rows(
    db: &Db,
    all: bool,
    active_limit: usize,
    history_limit: usize,
    page: RosterPage,
) -> Result<GatheredRows> {
    if all {
        let (rows, truncated) = db.dispatch_history_page(page.before, page.limit)?;
        let children = db.dispatch_child_stages()?;
        return Ok((rows, children, truncated));
    }

    const ACTIVE: [AgentDispatchStatus; 5] = [
        AgentDispatchStatus::Queued,
        AgentDispatchStatus::Spawning,
        AgentDispatchStatus::Running,
        AgentDispatchStatus::WaitingHuman,
        AgentDispatchStatus::PrOpen,
    ];
    let (mut active_rows, active_truncated) =
        db.newest_dispatches_with_status(&ACTIVE, active_limit)?;
    let (mut history_rows, history_truncated) =
        db.newest_dispatches_with_status(&[AgentDispatchStatus::Done], history_limit)?;
    active_rows.append(&mut history_rows);
    active_rows.sort_by(|left, right| {
        right
            .dispatched_at_ms
            .cmp(&left.dispatched_at_ms)
            .then_with(|| right.id.cmp(&left.id))
    });
    let children = db.dispatch_child_stages()?;
    Ok((active_rows, children, active_truncated || history_truncated))
}

/// The two git facts about a worktree, gathered together so they can be cached
/// per worktree rather than re-derived per roster row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct WorktreeGit {
    /// The branch tip, or empty when the worktree is gone or has no commits.
    head_sha: String,
    /// The tip is already an ancestor of the repo's target branch.
    merged_into_target: bool,
    /// Checkout discovery, target resolution or ancestry comparison failed, so
    /// the lane's merge status is unknown rather than proven unmerged.
    ancestry_unknown: bool,
}

/// Read a worktree's tip and whether it has already landed.
///
/// "Already landed" is answered with `merge-base --is-ancestor` against the
/// repo's configured target, never by diffing: a merged lane shows **no** diff,
/// so a diff-based test reads it as an empty change and files it as something
/// suspicious. That mistake put four already-landed lanes into a review queue.
fn worktree_git_facts(cfg: &Config, worktree: &Path) -> WorktreeGit {
    let loc = GitLoc::Local(worktree.to_path_buf());
    let head_sha = match loc.git_text(&["rev-parse", "HEAD"]) {
        Ok(head_sha) if !head_sha.is_empty() => head_sha,
        Ok(_) => return WorktreeGit::default(),
        Err(error) => {
            if !git_read_was_absent(&error) {
                tracing::warn!(worktree = %worktree.display(), %error, "could not read worktree Git facts");
            }
            // Gone, not a repository, or a failed Git read: the caller holds
            // this lane rather than reasoning about a tree that is unknown.
            return WorktreeGit::default();
        }
    };
    let root = match loc.git_text(&["rev-parse", "--show-toplevel"]) {
        Ok(root) if !root.is_empty() => root,
        Ok(_) => {
            return WorktreeGit {
                head_sha,
                merged_into_target: false,
                ancestry_unknown: true,
            };
        }
        Err(error) => {
            if !git_read_was_absent(&error) {
                tracing::warn!(worktree = %worktree.display(), %error, "could not read worktree Git facts");
            }
            return WorktreeGit {
                head_sha,
                merged_into_target: false,
                ancestry_unknown: true,
            };
        }
    };
    // Resolve and compare from the main checkout: `resolve_target` falls back
    // to `HEAD` when no default branch is discoverable, and `HEAD` of the
    // lane's own worktree is the lane's branch, which would mark every lane
    // already merged.
    let Some(repo_root) = crate::integrate::main_checkout(Path::new(&root)) else {
        tracing::warn!(
            worktree = %worktree.display(),
            root = %root,
            "could not discover the main checkout; holding the lane"
        );
        return WorktreeGit {
            head_sha,
            merged_into_target: false,
            ancestry_unknown: true,
        };
    };
    // A refused overlay keeps the global target branch inside
    // `repo_merge_queue`, so resolving it would compare against the wrong
    // branch. The fold entry bails on this; the supervisor holds the lane.
    if let Some(refusal) = cfg.workspace_overlay_refusal(&repo_root) {
        tracing::warn!(
            worktree = %worktree.display(),
            repo = %repo_root.display(),
            %refusal,
            "workspace overlay is ambiguous; holding the lane"
        );
        return WorktreeGit {
            head_sha,
            merged_into_target: false,
            ancestry_unknown: true,
        };
    }
    let target = match crate::integrate::resolve_target_checked(
        &cfg.repo_merge_queue(&repo_root),
        &repo_root,
    ) {
        Ok(target) => target,
        Err(error) => {
            tracing::warn!(
                worktree = %worktree.display(),
                %error,
                "could not resolve the merge target; holding the lane"
            );
            return WorktreeGit {
                head_sha,
                merged_into_target: false,
                ancestry_unknown: true,
            };
        }
    };
    let merged_into_target = match GitLoc::Local(repo_root).git_run(
        &["merge-base", "--is-ancestor", &head_sha, &target],
        &thegn_core::git_run::GitPolicy::read(thegn_core::remote::GITLOC_READ_DEADLINE),
        &std::sync::atomic::AtomicBool::new(false),
    ) {
        thegn_core::git_run::GitOutcome::Ok(_) | thegn_core::git_run::GitOutcome::EmptyOk => true,
        thegn_core::git_run::GitOutcome::Exit { code: Some(1), .. } => false,
        error => {
            tracing::warn!(
                worktree = %worktree.display(),
                %error,
                "could not verify worktree ancestry; holding the lane"
            );
            return WorktreeGit {
                head_sha,
                merged_into_target: false,
                ancestry_unknown: true,
            };
        }
    };
    WorktreeGit {
        head_sha,
        merged_into_target,
        ancestry_unknown: false,
    }
}

fn git_read_was_absent(error: &thegn_core::git_run::GitTextError) -> bool {
    matches!(
        error,
        thegn_core::git_run::GitTextError::Failed(thegn_core::git_run::GitOutcome::Exit {
            code: Some(128),
            ..
        })
    )
}

/// The lanes of one tracker issue (any spelling), active rows plus the newest
/// done window: exactly `supervise plan --issue <issue>` without `--all`. The
/// daemon stage executor's gatherer, so the executor and the audit surface can
/// never plan from different facts.
pub(crate) fn gather_lane(cfg: &Config, db: &Db, issue: &str, now_ms: i64) -> Result<Vec<Lane>> {
    gather(cfg, db, Some(issue), false, RosterPage::default(), now_ms)
}

// --- plan -------------------------------------------------------------------

fn plan(cfg: &Config, issue: Option<&str>, all: bool, page: RosterPage, json: bool) -> Result<()> {
    let db = Db::open()?;
    let now_ms = thegn_core::util::now_ms();
    let lanes = gather(cfg, &db, issue, all, page, now_ms)?;
    let facts: Vec<LaneFacts> = lanes.iter().map(|l| l.facts.clone()).collect();
    let actions = pipeline_supervise::plan(&facts, &cfg.pipeline, &cfg.pipeline.supervisor, now_ms);

    if json {
        let vals: Vec<serde_json::Value> = lanes
            .iter()
            .zip(&actions)
            .map(|(lane, action)| action_json(lane, action))
            .collect();
        return super::emit_json(&serde_json::json!({
            "enabled": cfg.pipeline.supervisor.enabled,
            "actions": vals,
        }));
    }

    if !cfg.pipeline.supervisor.enabled {
        outln!(
            "[pipeline.supervisor] enabled = false — this is what WOULD happen; nothing is applied."
        );
    }
    if lanes.is_empty() {
        outln!("no pipeline lanes on the roster.");
        return Ok(());
    }
    for (lane, action) in lanes.iter().zip(&actions) {
        outln!("{}", plan_line(lane, action));
    }
    Ok(())
}

fn plan_line(lane: &Lane, action: &SuperviseAction) -> String {
    format!(
        "row {:<5} {} {} {:<9} {}",
        lane.row.id,
        thegn_core::pipeline_report::display_fit(&lane.row.issue_id, 16),
        thegn_core::pipeline_report::display_fit(&lane.facts.stage, 12),
        action.token(),
        thegn_core::pipeline_report::display_cell(&describe(lane, action))
    )
}

/// The human-readable tail of a plan line: what the action would do, and what
/// permitted it.
fn describe(lane: &Lane, action: &SuperviseAction) -> String {
    match action {
        SuperviseAction::Validate {
            tasks, commit_sha, ..
        } if !tasks.is_empty() => {
            format!("{} @ {}", tasks.join(" + "), short(commit_sha))
        }
        SuperviseAction::Validate { commit_sha, .. } => format!("@ {}", short(commit_sha)),
        SuperviseAction::Advance {
            next_stage,
            authorized_by,
            ..
        } => format!("→ {next_stage}  ({})", authorized_by.describe()),
        SuperviseAction::Enqueue {
            commit_sha,
            authorized_by,
            ..
        } => format!(
            "→ merge queue @ {}  ({})",
            short(commit_sha),
            authorized_by.describe()
        ),
        SuperviseAction::Escalate { why, .. } => {
            let mut s = why.explain();
            // An approval that exists but does not apply is the most confusing
            // state to be in, so say what IS on record.
            if why.wants_primary() && !matches!(lane.approval, ApprovalState::Absent) {
                write!(s, " [{}]", lane.approval.explain()).expect("writing to String cannot fail");
            }
            s
        }
        SuperviseAction::Hold { why, .. } => (*why).to_string(),
    }
}

fn action_json(lane: &Lane, action: &SuperviseAction) -> serde_json::Value {
    let mut v = serde_json::json!({
        "row": lane.row.id,
        "issue": lane.row.issue_id,
        "stage": lane.facts.stage,
        "action": action.token(),
        "mutating": action.is_mutating(),
        "head": lane.facts.head_sha,
        "approval": lane.approval.token(),
        "detail": describe(lane, action),
    });
    match action {
        SuperviseAction::Validate { tasks, .. } => v["tasks"] = serde_json::json!(tasks),
        SuperviseAction::Advance {
            next_stage,
            authorized_by,
            ..
        } => {
            v["next_stage"] = serde_json::json!(next_stage);
            v["authorized_by"] = serde_json::json!(authorized_by.tokens());
            v["ungated"] = serde_json::json!(authorized_by.is_ungated());
        }
        SuperviseAction::Enqueue { authorized_by, .. } => {
            v["authorized_by"] = serde_json::json!(authorized_by.tokens());
            v["ungated"] = serde_json::json!(authorized_by.is_ungated());
        }
        SuperviseAction::Escalate { why, .. } => {
            v["reason"] = serde_json::json!(why.token());
            v["wants_primary"] = serde_json::json!(why.wants_primary());
        }
        SuperviseAction::Hold { .. } => {}
    }
    v
}

// --- status -----------------------------------------------------------------

fn status(
    cfg: &Config,
    issue: Option<&str>,
    all: bool,
    page: RosterPage,
    json: bool,
) -> Result<()> {
    let db = Db::open()?;
    let now_ms = thegn_core::util::now_ms();
    let lanes = gather(cfg, &db, issue, all, page, now_ms)?;
    let facts: Vec<LaneFacts> = lanes.iter().map(|l| l.facts.clone()).collect();
    let actions = pipeline_supervise::plan(&facts, &cfg.pipeline, &cfg.pipeline.supervisor, now_ms);

    // Grouped by what it asks of the reader, decisions first — the ordering is
    // the whole value of this verb over `plan`.
    let mut decisions = Vec::new();
    let mut findings = Vec::new();
    let mut moving = Vec::new();
    let mut held = Vec::new();
    for (lane, action) in lanes.iter().zip(&actions) {
        match action {
            SuperviseAction::Escalate { why, .. } if why.wants_primary() => {
                decisions.push((lane, action))
            }
            SuperviseAction::Escalate { .. } => findings.push((lane, action)),
            SuperviseAction::Validate { .. }
            | SuperviseAction::Advance { .. }
            | SuperviseAction::Enqueue { .. } => moving.push((lane, action)),
            SuperviseAction::Hold { .. } => held.push((lane, action)),
        }
    }

    if json {
        let group = |rows: &[(&Lane, &SuperviseAction)]| -> Vec<serde_json::Value> {
            rows.iter().map(|(l, a)| action_json(l, a)).collect()
        };
        return super::emit_json(&serde_json::json!({
            "enabled": cfg.pipeline.supervisor.enabled,
            "needs_you": group(&decisions),
            "findings": group(&findings),
            "in_flight": group(&moving),
            "held": group(&held),
        }));
    }

    if decisions.is_empty() && findings.is_empty() && moving.is_empty() {
        outln!("nothing owed: {} lane(s), all held.", held.len());
        return Ok(());
    }
    section("NEEDS YOU", &decisions);
    section("FINDINGS", &findings);
    section("IN FLIGHT", &moving);
    if !held.is_empty() {
        outln!("");
        outln!("held: {} lane(s) (see `thegn supervise plan`)", held.len());
    }
    Ok(())
}

fn section(title: &str, rows: &[(&Lane, &SuperviseAction)]) {
    if rows.is_empty() {
        return;
    }
    outln!("");
    outln!("{title}");
    for (lane, action) in rows {
        outln!("{}", section_line(lane, action));
    }
}

fn section_line(lane: &Lane, action: &SuperviseAction) -> String {
    format!(
        "  row {:<5} {} {} {}",
        lane.row.id,
        thegn_core::pipeline_report::display_fit(&lane.row.issue_id, 16),
        thegn_core::pipeline_report::display_fit(&lane.facts.stage, 12),
        thegn_core::pipeline_report::display_cell(&describe(lane, action))
    )
}

// --- validations ------------------------------------------------------------

fn validations(row: Option<i64>, want_digest: bool, json: bool) -> Result<()> {
    let db = Db::open()?;
    if let Some(value) = validations_to(&db, row, want_digest, json, |line| {
        outln!("{line}");
        Ok(())
    })? {
        super::emit_json(&value)
    } else {
        Ok(())
    }
}

fn validations_to(
    db: &Db,
    row: Option<i64>,
    want_digest: bool,
    json: bool,
    mut emit_line: impl FnMut(String) -> Result<()>,
) -> Result<Option<serde_json::Value>> {
    let rows: Vec<i64> = match row {
        Some(id) => vec![id],
        None => db.dispatch_ids_with_validations()?,
    };

    let mut vals = Vec::new();
    let mut recorded = 0usize;
    for id in rows {
        for v in db.validations_for_dispatch(id)? {
            recorded += 1;
            let digest = if want_digest || json {
                db.validation_digest(id, &v.task, &v.commit_sha)?
                    .unwrap_or_default()
            } else {
                String::new()
            };
            if json {
                vals.push(serde_json::json!({
                    "row": id,
                    "task": v.task,
                    "class": v.class.as_str(),
                    "commit": v.commit_sha,
                    "attempts": v.attempts,
                    "digest": digest,
                }));
            } else {
                emit_line(validation_line(id, &v))?;
                if want_digest && !digest.is_empty() {
                    for line in validation_digest_lines(&digest) {
                        emit_line(format!("      {line}"))?;
                    }
                }
            }
        }
    }
    if json {
        return Ok(Some(serde_json::json!({ "validations": vals })));
    }
    if recorded == 0 {
        emit_line("no validation runs recorded.".to_string())?;
    }
    Ok(None)
}

fn validation_line(id: i64, validation: &ValidationRecord) -> String {
    format!(
        "row {:<5} {} {:<18} @ {}  (attempt {})",
        id,
        thegn_core::pipeline_report::display_fit(&validation.task, 12),
        validation.class.as_str(),
        short(&thegn_core::pipeline_report::display_cell(
            &validation.commit_sha,
        )),
        validation.attempts
    )
}

fn validation_digest_lines(digest: &str) -> Vec<String> {
    digest
        .lines()
        .map(thegn_core::pipeline_report::display_cell)
        .collect()
}

/// Abbreviate a commit for display. Never used for comparison — matching is
/// [`thegn_core::pipeline_approval`]'s job and is prefix-aware in both
/// directions.
fn short(sha: &str) -> String {
    sha.chars().take(9).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    // Test fixtures seed dispatch rows through the store trait.
    use std::sync::Arc;

    use crate::daemon::stage_executor::{Clock, DbOpener, planning_input};
    use thegn_core::config_pipeline::Requirement;
    use thegn_core::config_pipeline::{Pipeline, PipelineStage};
    use thegn_core::issue::AgentDispatchStatus;
    use thegn_core::pipeline_approval::{Approval, ApprovalState, state_for};
    use thegn_core::pipeline_supervise::{EscalationReason, SuperviseAction};
    use thegn_core::store::NotificationStore as _;
    use unicode_width::UnicodeWidthStr;

    const HEAD: &str = "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901";

    fn lane(action_stage: &str) -> Lane {
        let row = AgentDispatch {
            id: 677,
            issue_id: "linear:THE-407".into(),
            worktree_path: "/tmp/wt".into(),
            agent_name: "codex".into(),
            dispatched_at_ms: 0,
            status: AgentDispatchStatus::Done,
            stage: Some(action_stage.into()),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            note: None,
            chunk_path: None,
            report: None,
            exit_code: Some(0),
            exited_at_ms: Some(0),
        };
        let facts = LaneFacts {
            row: 677,
            issue_id: "linear:THE-407".into(),
            stage: action_stage.into(),
            status: AgentDispatchStatus::Done,
            worker_live: false,
            head_sha: HEAD.into(),
            merged_into_target: false,
            merge_ancestry_unknown: false,
            enqueued: false,
            artifact_tracked: true,
            worktree_unknown: false,
            report_present: true,
            validations: vec![],
            approval: None,
            child_stages: vec![],
        };
        Lane {
            row,
            facts,
            approval: ApprovalState::Absent,
        }
    }

    fn insert_row(
        db: &Db,
        stage: &str,
        parent_id: Option<i64>,
        status: AgentDispatchStatus,
    ) -> i64 {
        let id = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch {
                issue_id: "linear:THE-1182",
                worktree_path: "/tmp/supervise-bounded-read",
                agent_name: "codex",
                stage: Some(stage),
                parent_id,
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(id, status).unwrap();
        id
    }

    fn insert_issue_row(
        db: &Db,
        issue_id: &str,
        worktree_path: &str,
        status: AgentDispatchStatus,
    ) -> i64 {
        let id = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch {
                issue_id,
                worktree_path,
                agent_name: "codex",
                stage: Some("code"),
                parent_id: None,
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(id, status).unwrap();
        id
    }

    #[expect(clippy::disallowed_methods)]
    fn fixture_git(path: &Path, args: &[&str]) -> String {
        let output = thegn_core::util::git_cmd(path)
            .args(["-c", "commit.gpgsign=false"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn worktree_git_facts_fail_closed_for_absent_detached_and_unmerged_paths() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert_eq!(
            worktree_git_facts(&Config::default(), &missing),
            WorktreeGit::default()
        );

        let file = dir.path().join("not-a-repo");
        std::fs::write(&file, "not git").unwrap();
        assert_eq!(
            worktree_git_facts(&Config::default(), &file),
            WorktreeGit::default()
        );

        fixture_git(dir.path(), &["init", "-q", "-b", "main"]);
        fixture_git(dir.path(), &["config", "user.name", "fixture"]);
        fixture_git(
            dir.path(),
            &["config", "user.email", "fixture@example.invalid"],
        );
        fixture_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "base"]);
        let base = fixture_git(dir.path(), &["rev-parse", "HEAD"]);

        fixture_git(dir.path(), &["checkout", "--detach", "main"]);
        let detached = worktree_git_facts(&Config::default(), dir.path());
        assert_eq!(detached.head_sha, base);
        assert!(detached.merged_into_target);

        fixture_git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.path().join("change"), "change\n").unwrap();
        fixture_git(dir.path(), &["add", "change"]);
        fixture_git(dir.path(), &["commit", "-q", "-m", "feature"]);
        let unmerged = worktree_git_facts(&Config::default(), dir.path());
        assert!(!unmerged.head_sha.is_empty());
        assert!(!unmerged.merged_into_target);
    }

    #[test]
    fn worktree_git_facts_compares_against_the_main_checkout_target() {
        let dir = tempfile::tempdir().unwrap();
        fixture_git(dir.path(), &["init", "-q", "-b", "trunk"]);
        fixture_git(dir.path(), &["config", "user.name", "fixture"]);
        fixture_git(
            dir.path(),
            &["config", "user.email", "fixture@example.invalid"],
        );
        fixture_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "base"]);
        let worktree = dir.path().join("lane");
        let lane = worktree.to_str().unwrap();
        fixture_git(
            dir.path(),
            &["worktree", "add", "-q", "-b", "feature", lane],
        );
        std::fs::write(worktree.join("change"), "change\n").unwrap();
        fixture_git(&worktree, &["add", "change"]);
        fixture_git(&worktree, &["commit", "-q", "-m", "feature"]);

        let unmerged = worktree_git_facts(&Config::default(), &worktree);
        assert!(!unmerged.head_sha.is_empty());
        assert!(
            !unmerged.merged_into_target,
            "a feature commit in a linked worktree is not merged into trunk"
        );

        fixture_git(dir.path(), &["merge", "-q", "--no-edit", "feature"]);
        let merged = worktree_git_facts(&Config::default(), &worktree);
        assert!(!merged.ancestry_unknown);
        assert!(merged.merged_into_target);
    }

    #[test]
    fn worktree_git_facts_uses_the_repo_workspace_target_override() {
        let dir = tempfile::tempdir().unwrap();
        fixture_git(dir.path(), &["init", "-q", "-b", "main"]);
        fixture_git(dir.path(), &["config", "user.name", "fixture"]);
        fixture_git(
            dir.path(),
            &["config", "user.email", "fixture@example.invalid"],
        );
        fixture_git(dir.path(), &["commit", "--allow-empty", "-q", "-m", "base"]);
        fixture_git(dir.path(), &["branch", "release"]);
        let worktree = dir.path().join("lane");
        fixture_git(
            dir.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );
        std::fs::write(worktree.join("change"), "change\n").unwrap();
        fixture_git(&worktree, &["add", "change"]);
        fixture_git(&worktree, &["commit", "-q", "-m", "feature"]);
        // The feature landed on `release` but not on the global default branch `main`.
        fixture_git(dir.path(), &["branch", "-f", "release", "feature"]);

        let global = worktree_git_facts(&Config::default(), &worktree);
        assert!(!global.ancestry_unknown);
        assert!(!global.merged_into_target);

        let mut cfg = Config::default();
        cfg.workspace.insert(
            thegn_core::config::workspace_slug(dir.path()),
            thegn_core::config::WorkspaceConfig {
                repo_path: Some(dir.path().to_string_lossy().into_owned()),
                merge_queue: thegn_core::config::MergeQueueOverlay {
                    target_branch: Some("release".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let overlaid = worktree_git_facts(&cfg, &worktree);
        assert!(!overlaid.ancestry_unknown);
        assert!(
            overlaid.merged_into_target,
            "the trusted per-repo target override controls the merge fact"
        );
    }

    #[test]
    fn worktree_git_facts_holds_when_the_workspace_overlay_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("widgets");
        std::fs::create_dir_all(&repo).unwrap();
        fixture_git(&repo, &["init", "-q", "-b", "main"]);
        fixture_git(&repo, &["config", "user.name", "fixture"]);
        fixture_git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        fixture_git(&repo, &["commit", "--allow-empty", "-q", "-m", "base"]);
        let worktree = dir.path().join("lane");
        fixture_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );

        let mut cfg = Config::default();
        cfg.workspace.insert(
            "widgets".into(),
            thegn_core::config::WorkspaceConfig::default(),
        );
        assert!(cfg.workspace_overlay_refusal(&repo).is_some());
        let facts = worktree_git_facts(&cfg, &worktree);
        assert!(!facts.head_sha.is_empty());
        assert!(facts.ancestry_unknown);
        assert!(!facts.merged_into_target);
    }

    #[test]
    fn issue_filter_matches_every_spelling_of_one_issue() {
        assert!(issue_selected("linear:THE-407", Some("THE-407")));
        assert!(issue_selected("linear:THE-407", Some("LINEAR:the-407")));
        assert!(issue_selected("linear:THE-407", Some("linear:THE-407")));
        assert!(issue_selected("linear:THE-407", None));
        assert!(!issue_selected("linear:THE-407", Some("jira:THE-407")));
        assert!(!issue_selected("linear:THE-407", Some("THE-408")));
    }

    #[test]
    fn gather_issue_filter_keeps_rows_stored_under_another_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        let worktree_path = dir.path().display().to_string();
        let matched = insert_issue_row(
            &db,
            "linear:THE-407",
            &worktree_path,
            AgentDispatchStatus::Running,
        );
        let other = insert_issue_row(&db, "THE-408", &worktree_path, AgentDispatchStatus::Running);

        let lanes = gather(
            &Config::default(),
            &db,
            Some("THE-407"),
            false,
            RosterPage::default(),
            0,
        )
        .unwrap();
        assert_eq!(
            lanes.iter().map(|lane| lane.row.id).collect::<Vec<_>>(),
            vec![matched]
        );
        assert!(!lanes.iter().any(|lane| lane.row.id == other));
    }

    #[test]
    fn gather_lane_matches_gather_for_one_issue() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        let worktree_path = dir.path().display().to_string();
        let running = insert_issue_row(
            &db,
            "linear:THE-407",
            &worktree_path,
            AgentDispatchStatus::Running,
        );
        let done = insert_issue_row(&db, "THE-407", &worktree_path, AgentDispatchStatus::Done);
        insert_issue_row(
            &db,
            "linear:THE-408",
            &worktree_path,
            AgentDispatchStatus::Running,
        );
        // A closed row is outside the non-`--all` view in both gatherers.
        insert_issue_row(
            &db,
            "linear:THE-407",
            &worktree_path,
            AgentDispatchStatus::Abandoned,
        );

        let cfg = Config::default();
        let via_gather = gather(
            &cfg,
            &db,
            Some("linear:THE-407"),
            false,
            RosterPage::default(),
            0,
        )
        .unwrap();
        let via_lane = gather_lane(&cfg, &db, "linear:THE-407", 0).unwrap();
        let ids = |lanes: &[Lane]| lanes.iter().map(|lane| lane.row.id).collect::<Vec<_>>();
        assert_eq!(ids(&via_lane), ids(&via_gather));
        let mut sorted = ids(&via_lane);
        sorted.sort_unstable();
        assert_eq!(sorted, vec![running, done]);
        for (a, b) in via_lane.iter().zip(&via_gather) {
            assert_eq!(a.facts, b.facts);
            assert_eq!(a.approval, b.approval);
        }
    }

    #[test]
    fn planning_input_uses_its_store_and_clock_for_approval_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let first = Db::open_at(&dir.path().join("first/state.db")).unwrap();
        let repo = dir.path().join("worktree");
        std::fs::create_dir_all(&repo).unwrap();
        fixture_git(&repo, &["init", "-q", "-b", "main"]);
        fixture_git(&repo, &["config", "user.name", "fixture"]);
        fixture_git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        fixture_git(&repo, &["commit", "--allow-empty", "-q", "-m", "base"]);
        fixture_git(&repo, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("change"), "change\n").unwrap();
        fixture_git(&repo, &["add", "change"]);
        fixture_git(&repo, &["commit", "-q", "-m", "feature"]);
        let head = fixture_git(&repo, &["rev-parse", "HEAD"]);

        let row = insert_issue_row(
            &first,
            "linear:THE-407",
            repo.to_str().unwrap(),
            AgentDispatchStatus::Done,
        );
        first
            .grant_approval(&Approval {
                issue_id: "linear:THE-407".into(),
                stage: "code".into(),
                commit_sha: head,
                approver: "fixture".into(),
                note: None,
                granted_at_ms: 0,
                expires_at_ms: Some(5_000),
                revoked_at_ms: None,
            })
            .unwrap();

        let mut cfg = Config::default();
        let code = PipelineStage {
            name: "code".into(),
            next: Some("review".into()),
            ..PipelineStage::default()
        };
        let review = PipelineStage {
            name: "review".into(),
            requires: vec!["approval".into()],
            ..PipelineStage::default()
        };
        cfg.pipeline.stages = vec![code, review];
        cfg.pipeline.supervisor.enabled = true;
        cfg.pipeline.supervisor.approval_ttl_secs = 0;

        let first_path = dir.path().join("first/state.db");
        let second_path = dir.path().join("second/state.db");
        let first_opener: DbOpener = Arc::new(move || Db::open_at(&first_path));
        let second_opener: DbOpener = Arc::new(move || Db::open_at(&second_path));
        let before_clock: Clock = Arc::new(|| 4_999);
        let after_clock: Clock = Arc::new(|| 5_001);
        let before = planning_input(&first_opener, &before_clock, &cfg, "linear:THE-407")
            .unwrap()
            .unwrap();
        let after = planning_input(&first_opener, &after_clock, &cfg, "linear:THE-407")
            .unwrap()
            .unwrap();
        assert!(
            planning_input(&second_opener, &before_clock, &cfg, "linear:THE-407")
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].0.row.id, row);
        assert_eq!(before[0].0.approval, ApprovalState::Live);
        assert!(matches!(&before[0].1, SuperviseAction::Advance { .. }));
        assert_eq!(
            after[0].0.approval,
            ApprovalState::Expired { deadline_ms: 5_000 }
        );
        assert!(matches!(
            &after[0].1,
            SuperviseAction::Escalate {
                why: EscalationReason::AwaitingApproval { .. },
                ..
            }
        ));
    }

    #[test]
    fn planning_input_holds_a_lane_when_the_merge_target_cannot_be_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let db = Db::open_at(&db_path).unwrap();
        let repo = dir.path().join("worktree");
        std::fs::create_dir_all(&repo).unwrap();
        fixture_git(&repo, &["init", "-q", "-b", "trunk"]);
        fixture_git(&repo, &["config", "user.name", "fixture"]);
        fixture_git(&repo, &["config", "user.email", "fixture@example.invalid"]);
        fixture_git(&repo, &["commit", "--allow-empty", "-q", "-m", "base"]);
        // An unexpected origin/HEAD symref makes the default-branch probe fail.
        fixture_git(
            &repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/heads/trunk",
            ],
        );
        let worktree = dir.path().join("lane");
        fixture_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );
        std::fs::write(worktree.join("change"), "change\n").unwrap();
        fixture_git(&worktree, &["add", "change"]);
        fixture_git(&worktree, &["commit", "-q", "-m", "feature"]);
        let head = fixture_git(&worktree, &["rev-parse", "HEAD"]);

        insert_issue_row(
            &db,
            "linear:THE-407",
            worktree.to_str().unwrap(),
            AgentDispatchStatus::Done,
        );
        db.grant_approval(&Approval {
            issue_id: "linear:THE-407".into(),
            stage: "code".into(),
            commit_sha: head,
            approver: "fixture".into(),
            note: None,
            granted_at_ms: 0,
            expires_at_ms: None,
            revoked_at_ms: None,
        })
        .unwrap();

        let mut cfg = Config::default();
        cfg.pipeline.stages = vec![
            PipelineStage {
                name: "code".into(),
                next: Some("review".into()),
                ..PipelineStage::default()
            },
            PipelineStage {
                name: "review".into(),
                requires: vec!["approval".into()],
                ..PipelineStage::default()
            },
        ];
        cfg.pipeline.supervisor.enabled = true;

        let open_db: DbOpener = Arc::new(move || Db::open_at(&db_path));
        let clock: Clock = Arc::new(|| 0);
        let planned = planning_input(&open_db, &clock, &cfg, "linear:THE-407")
            .unwrap()
            .unwrap();
        assert_eq!(planned.len(), 1);
        assert!(planned[0].0.facts.merge_ancestry_unknown);
        assert!(
            matches!(&planned[0].1, SuperviseAction::Hold { .. }),
            "an unreadable target must hold the lane, got {:?}",
            planned[0].1
        );
        assert!(!planned[0].1.is_mutating());
    }

    #[test]
    fn an_unstamped_parked_row_keeps_worker_live_unknown_safe() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        let worktree_path = dir.path().display().to_string();
        let id = insert_issue_row(
            &db,
            "linear:THE-407",
            &worktree_path,
            AgentDispatchStatus::WaitingHuman,
        );

        let lanes = gather(
            &Config::default(),
            &db,
            None,
            false,
            RosterPage::default(),
            0,
        )
        .unwrap();
        let lane = lanes.iter().find(|lane| lane.row.id == id).unwrap();
        assert_eq!(
            pipeline_run::row_liveness(&lane.row, 0),
            RowLiveness::Parked
        );
        assert!(lane.facts.worker_live);
    }

    #[test]
    fn parent_artifact_requires_a_verified_worktree_snapshot() {
        let code = PipelineStage {
            name: "code".into(),
            next: Some("review".into()),
            ..PipelineStage::default()
        };
        let review = PipelineStage {
            name: "review".into(),
            requires: vec![Requirement::ParentArtifact.as_str().into()],
            ..PipelineStage::default()
        };
        let chart = Pipeline {
            stages: vec![code, review],
            ..Default::default()
        };

        for (label, state, expected_action) in [
            (
                "unknown",
                Some(pipeline_run::WorktreeState::Unknown),
                "escalate",
            ),
            // A moving HEAD/artifact/status probe is deliberately collapsed to
            // Unknown by dispatch verification, and stays unsafe here.
            (
                "moved",
                Some(pipeline_run::WorktreeState::Unknown),
                "escalate",
            ),
            (
                "verified",
                Some(pipeline_run::WorktreeState::Clean),
                "advance",
            ),
        ] {
            let mut facts = lane("code").facts;
            facts.worktree_unknown = worktree_snapshot_unknown(state.as_ref());
            let action = pipeline_supervise::plan(
                &[facts],
                &chart,
                &thegn_core::config_pipeline::Supervisor::default(),
                0,
            )
            .pop()
            .expect("one lane produces one action");
            assert_eq!(action.token(), expected_action, "{label}: {action:?}");
        }
    }

    #[test]
    fn gather_rows_default_reads_active_rows_and_the_newest_done_window() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        let running_first = insert_row(&db, "running-first", None, AgentDispatchStatus::Running);
        let running_second = insert_row(&db, "running-second", None, AgentDispatchStatus::Running);
        let done_first = insert_row(&db, "done-first", None, AgentDispatchStatus::Done);
        insert_row(&db, "done-second", None, AgentDispatchStatus::Done);
        insert_row(&db, "done-third", None, AgentDispatchStatus::Done);
        let failed = insert_row(&db, "failed", None, AgentDispatchStatus::Failed);

        let all_rows = db.list_dispatches().unwrap();
        let mut expected = all_rows
            .iter()
            .filter(|row| row.status == AgentDispatchStatus::Running)
            .map(|row| (row.dispatched_at_ms, row.id))
            .collect::<Vec<_>>();
        let mut done = all_rows
            .iter()
            .filter(|row| row.status == AgentDispatchStatus::Done)
            .map(|row| (row.dispatched_at_ms, row.id))
            .collect::<Vec<_>>();
        done.sort_unstable_by(|left, right| right.cmp(left));
        expected.extend(done.into_iter().take(2));
        expected.sort_unstable_by(|left, right| right.cmp(left));
        let expected = expected.into_iter().map(|(_, id)| id).collect::<Vec<_>>();

        let (limited, children, truncated) =
            gather_rows(&db, false, 10, 2, RosterPage::default()).unwrap();
        assert!(truncated);
        assert!(children.is_empty());
        assert_eq!(
            limited.iter().map(|row| row.id).collect::<Vec<_>>(),
            expected
        );

        let (complete_window, children, truncated) =
            gather_rows(&db, false, 10, 10, RosterPage::default()).unwrap();
        assert!(!truncated);
        assert!(children.is_empty());
        assert_eq!(complete_window.len(), 5);
        let got = complete_window.iter().map(|row| row.id).collect::<Vec<_>>();
        assert!(got.contains(&running_first));
        assert!(got.contains(&running_second));
        assert!(got.contains(&done_first));
        assert!(!got.contains(&failed));
    }

    #[test]
    fn gather_rows_default_keeps_the_newest_active_rows_when_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        let oldest = insert_row(&db, "oldest", None, AgentDispatchStatus::Running);
        let middle = insert_row(&db, "middle", None, AgentDispatchStatus::Running);
        let newest = insert_row(&db, "newest", None, AgentDispatchStatus::Running);

        let (rows, children, truncated) =
            gather_rows(&db, false, 2, 2, RosterPage::default()).unwrap();
        assert!(truncated);
        assert!(children.is_empty());
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![newest, middle]
        );
        assert!(!rows.iter().any(|row| row.id == oldest));
    }

    #[test]
    fn gather_rows_child_stages_cover_children_outside_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        let parent = insert_row(&db, "parent", None, AgentDispatchStatus::Done);
        insert_row(&db, "child-stage", Some(parent), AgentDispatchStatus::Done);
        insert_row(&db, "newest", None, AgentDispatchStatus::Done);

        let (rows, children, truncated) =
            gather_rows(&db, false, 10, 1, RosterPage::default()).unwrap();
        assert!(truncated);
        assert_eq!(rows.len(), 1);
        assert_eq!(children[&parent], vec![String::from("child-stage")]);
        assert!(!rows.iter().any(|row| row.id == parent));
    }

    #[test]
    fn human_plan_and_section_lines_replace_hostile_identity_cells() {
        let mut lane = lane("code");
        lane.row.issue_id = "linear:X\x1b]52;c;ZXZpbA==\x07".into();
        lane.facts.issue_id = lane.row.issue_id.clone();
        lane.facts.stage = "code\u{202e}".into();
        let action = SuperviseAction::Hold {
            row: lane.row.id,
            why: "waiting",
        };

        for line in [plan_line(&lane, &action), section_line(&lane, &action)] {
            assert!(!line.contains('\x1b'), "{line:?}");
            assert!(!line.contains('\x07'), "{line:?}");
            assert!(!line.contains('\u{202e}'), "{line:?}");
            assert!(line.contains('\u{fffd}'), "{line:?}");
        }
    }

    #[test]
    fn human_plan_and_section_lines_sanitize_describe_tail() {
        let hostile_stage = "code\x1b]52;c;ZXZpbA==\x07\u{202e}";
        let mut l = lane(hostile_stage);
        l.row.stage = Some(hostile_stage.into());
        l.facts.stage = hostile_stage.into();
        let action = SuperviseAction::Escalate {
            row: l.row.id,
            why: thegn_core::pipeline_supervise::EscalationReason::AwaitingApproval {
                stage: hostile_stage.into(),
                commit_sha: HEAD.into(),
            },
        };

        for line in [plan_line(&l, &action), section_line(&l, &action)] {
            assert!(!line.contains('\x1b'), "{line:?}");
            assert!(!line.contains('\x07'), "{line:?}");
            assert!(!line.contains('\u{202e}'), "{line:?}");
        }
    }

    #[test]
    fn human_plan_and_section_lines_sanitize_superseded_approval_tail() {
        let mut l = lane("code");
        l.approval = ApprovalState::Superseded {
            approved: "1111111\x1b[2J".into(),
            head: HEAD.into(),
        };
        let action = SuperviseAction::Escalate {
            row: l.row.id,
            why: thegn_core::pipeline_supervise::EscalationReason::AwaitingApproval {
                stage: "code".into(),
                commit_sha: HEAD.into(),
            },
        };

        for line in [plan_line(&l, &action), section_line(&l, &action)] {
            assert!(!line.contains('\x1b'), "{line:?}");
        }
    }

    #[test]
    fn human_plan_identity_prefix_has_fixed_display_width() {
        let action = SuperviseAction::Hold {
            row: 677,
            why: "waiting",
        };
        let mut benign = lane("code");
        let mut hostile_width = lane("日本語日本語日本語");
        hostile_width.row.issue_id = "i".repeat(200);
        let lines = [
            plan_line(&benign, &action),
            plan_line(&hostile_width, &action),
        ];
        let token = format!(" {} ", action.token());
        let widths: Vec<_> = lines
            .iter()
            .map(|line| UnicodeWidthStr::width(line.split_once(&token).unwrap().0))
            .collect();
        assert_eq!(widths[0], widths[1]);
        benign.row.issue_id = "a much longer ordinary issue identifier".into();
        let third = plan_line(&benign, &action);
        assert_eq!(
            widths[0],
            UnicodeWidthStr::width(third.split_once(&token).unwrap().0)
        );
    }

    #[test]
    fn validation_human_lines_replace_hostile_fields_and_digest_text() {
        let validation = ValidationRecord {
            task: "tests\x1b]52;c;ZXZpbA==\x07\u{202e}".into(),
            class: thegn_core::pipeline_validate::ValidationClass::Green,
            commit_sha: format!("{HEAD}\u{202e}"),
            attempts: 1,
        };
        let line = validation_line(677, &validation);
        let digest = validation_digest_lines("safe\x1b]52;c;ZXZpbA==\x07\u{202e}\nsecond");
        for text in std::iter::once(line).chain(digest) {
            assert!(!text.contains('\x1b'), "{text:?}");
            assert!(!text.contains('\x07'), "{text:?}");
            assert!(!text.contains('\u{202e}'), "{text:?}");
        }
    }

    #[test]
    fn human_validations_listing_omits_the_empty_note_when_runs_exist() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        let mut empty = Vec::new();
        assert!(
            validations_to(&db, None, false, false, |line| {
                empty.push(line);
                Ok(())
            })
            .unwrap()
            .is_none()
        );
        assert_eq!(empty, vec!["no validation runs recorded.".to_string()]);

        let id = insert_row(&db, "code", None, AgentDispatchStatus::Done);
        db.record_validation(
            &thegn_core::db_pipeline_supervise::ValidationOutcome {
                dispatch_id: id,
                task: "tests",
                commit_sha: HEAD,
                class: thegn_core::pipeline_validate::ValidationClass::Green,
                exit_code: Some(0),
                digest: "ok",
            },
            1,
        )
        .unwrap();
        for row in [None, Some(id)] {
            let mut lines = Vec::new();
            assert!(
                validations_to(&db, row, true, false, |line| {
                    lines.push(line);
                    Ok(())
                })
                .unwrap()
                .is_none()
            );
            assert!(lines[0].contains("tests"), "{lines:?}");
            assert!(
                !lines.iter().any(|line| line.contains("no validation runs")),
                "listed runs must not also claim none were recorded: {lines:?}"
            );
        }
    }

    #[test]
    fn an_advance_line_names_what_authorized_it() {
        // The audit property: a plan must say WHY, not only WHAT, or reading it
        // establishes nothing about whether the gates are working.
        let l = lane("code");
        let a = SuperviseAction::Advance {
            row: 677,
            next_stage: "review".into(),
            authorized_by: vec![Requirement::ParentArtifact, Requirement::Approval].into(),
        };
        let s = describe(&l, &a);
        assert!(s.contains("review"), "{s}");
        assert!(s.contains("parent_artifact"), "{s}");
        assert!(s.contains("approval"), "{s}");
    }

    #[test]
    fn an_ungated_advance_is_spelled_out_rather_than_left_blank() {
        // Found by running `supervise plan` against the live chart: a stage
        // with no `requires` printed "(authorized by: )". An ungated transition
        // is the most consequential thing a chart can say, so it must read as
        // a statement, not as a rendering bug.
        let l = lane("maintenance-investigate");
        let a = SuperviseAction::Advance {
            row: 665,
            next_stage: "maintenance-code".into(),
            authorized_by: Vec::new().into(),
        };
        let s = describe(&l, &a);
        assert!(s.contains("ungated"), "{s}");
        assert!(!s.contains("()"), "rendered an empty authorization: {s}");

        let v = action_json(&l, &a);
        assert_eq!(v["ungated"], true);
        assert_eq!(v["authorized_by"], serde_json::json!([]));
    }

    #[test]
    fn an_awaiting_approval_line_names_the_commit_to_review() {
        let l = lane("code");
        let a = SuperviseAction::Escalate {
            row: 677,
            why: thegn_core::pipeline_supervise::EscalationReason::AwaitingApproval {
                stage: "code".into(),
                commit_sha: HEAD.into(),
            },
        };
        assert!(
            describe(&l, &a).contains(HEAD),
            "must name the exact commit"
        );
    }

    #[test]
    fn a_superseded_approval_is_spelled_out_rather_than_reported_as_absent() {
        // The most confusing state to be in: you approved something, and the
        // lane still will not move. The line must say what is on record.
        let mut l = lane("code");
        l.approval = ApprovalState::Superseded {
            approved: "1111111".into(),
            head: HEAD.into(),
        };
        let a = SuperviseAction::Escalate {
            row: 677,
            why: thegn_core::pipeline_supervise::EscalationReason::AwaitingApproval {
                stage: "code".into(),
                commit_sha: HEAD.into(),
            },
        };
        let s = describe(&l, &a);
        assert!(s.contains("1111111"), "did not say what was approved: {s}");
        assert!(s.contains("re-review"), "did not name the remedy: {s}");
    }

    #[test]
    fn a_hold_explains_itself() {
        let l = lane("code");
        let a = SuperviseAction::Hold {
            row: 677,
            why: "already merged into the target branch",
        };
        assert_eq!(describe(&l, &a), "already merged into the target branch");
    }

    #[test]
    fn the_json_shape_carries_the_audit_fields() {
        let l = lane("code");
        let a = SuperviseAction::Advance {
            row: 677,
            next_stage: "review".into(),
            authorized_by: vec![Requirement::Approval].into(),
        };
        let v = action_json(&l, &a);
        assert_eq!(v["row"], 677);
        assert_eq!(v["action"], "advance");
        assert_eq!(v["mutating"], true);
        assert_eq!(v["next_stage"], "review");
        assert_eq!(v["authorized_by"][0], "approval");
        assert_eq!(v["head"], HEAD);
    }

    #[test]
    fn a_json_escalation_says_whether_it_wants_a_person() {
        let l = lane("code");
        for (why, wants) in [
            (
                thegn_core::pipeline_supervise::EscalationReason::AwaitingApproval {
                    stage: "code".into(),
                    commit_sha: HEAD.into(),
                },
                true,
            ),
            (
                thegn_core::pipeline_supervise::EscalationReason::HandoffIncomplete {
                    missing: Requirement::ParentReport,
                },
                false,
            ),
        ] {
            let v = action_json(&l, &SuperviseAction::Escalate { row: 677, why });
            assert_eq!(v["wants_primary"], wants);
            assert_eq!(v["mutating"], false);
        }
    }

    #[test]
    fn short_never_splits_a_multibyte_character() {
        assert_eq!(short(HEAD).len(), 9);
        assert_eq!(short("abc"), "abc");
        assert_eq!(short(""), "");
    }

    #[test]
    fn a_live_approval_state_round_trips_into_the_line() {
        let a = Approval {
            issue_id: "linear:THE-407".into(),
            stage: "code".into(),
            commit_sha: HEAD.into(),
            approver: "blake".into(),
            note: None,
            granted_at_ms: 0,
            expires_at_ms: None,
            revoked_at_ms: None,
        };
        assert!(state_for(Some(&a), HEAD, 1, 0).is_live());
    }

    #[test]
    fn gather_rows_all_reads_one_keyset_page() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        insert_row(&db, "one", None, AgentDispatchStatus::Done);
        insert_row(&db, "two", None, AgentDispatchStatus::Failed);
        insert_row(&db, "three", None, AgentDispatchStatus::Running);
        insert_row(&db, "four", None, AgentDispatchStatus::Done);
        insert_row(&db, "five", None, AgentDispatchStatus::Failed);

        let expected = db
            .list_dispatches()
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>();
        let (first, _, first_truncated) = gather_rows(
            &db,
            true,
            10,
            10,
            RosterPage {
                limit: 2,
                before: None,
            },
        )
        .unwrap();
        let first_ids = first.iter().map(|row| row.id).collect::<Vec<_>>();
        assert!(first_truncated);
        assert_eq!(first_ids.as_slice(), &expected[..2]);

        let cursor = *first_ids.last().unwrap();
        let (second, _, second_truncated) = gather_rows(
            &db,
            true,
            10,
            10,
            RosterPage {
                limit: 2,
                before: Some(cursor),
            },
        )
        .unwrap();
        let second_ids = second.iter().map(|row| row.id).collect::<Vec<_>>();
        assert!(second_truncated);
        assert_eq!(second_ids.as_slice(), &expected[2..4]);

        let cursor = *second_ids.last().unwrap();
        let (third, _, third_truncated) = gather_rows(
            &db,
            true,
            10,
            10,
            RosterPage {
                limit: 2,
                before: Some(cursor),
            },
        )
        .unwrap();
        let third_ids = third.iter().map(|row| row.id).collect::<Vec<_>>();
        assert!(!third_truncated);
        assert_eq!(third_ids.as_slice(), &expected[4..]);

        let walked = first_ids
            .into_iter()
            .chain(second_ids)
            .chain(third_ids)
            .collect::<Vec<_>>();
        assert_eq!(walked, expected);
    }

    #[test]
    fn gather_rows_all_child_stages_cover_children_outside_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        let parent = insert_row(&db, "parent", None, AgentDispatchStatus::Done);
        insert_row(&db, "child-stage", Some(parent), AgentDispatchStatus::Done);
        let newest = insert_row(&db, "newest", None, AgentDispatchStatus::Done);

        let (rows, children, truncated) = gather_rows(
            &db,
            true,
            10,
            10,
            RosterPage {
                limit: 1,
                before: None,
            },
        )
        .unwrap();
        assert!(truncated);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, newest);
        assert_eq!(children[&parent], vec![String::from("child-stage")]);
    }

    #[test]
    fn gather_rows_all_refuses_an_unknown_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("sup.db")).unwrap();
        insert_row(&db, "one", None, AgentDispatchStatus::Done);

        let result = gather_rows(
            &db,
            true,
            10,
            10,
            RosterPage {
                limit: 2,
                before: Some(9_999),
            },
        );
        assert!(matches!(result, Err(error) if error.to_string().contains("--before cursor")));
    }

    #[test]
    fn supervise_page_args_require_all_and_stay_in_range() {
        use clap::Parser as _;

        for action in ["plan", "status"] {
            assert!(
                crate::Cli::try_parse_from([
                    "thegn",
                    "supervise",
                    action,
                    "--all",
                    "--limit",
                    "5",
                    "--before",
                    "7",
                ])
                .is_ok()
            );
        }

        for args in [
            ["thegn", "supervise", "plan", "--limit", "5"].as_slice(),
            ["thegn", "supervise", "status", "--before", "7"].as_slice(),
            ["thegn", "supervise", "plan", "--all", "--limit", "0"].as_slice(),
            ["thegn", "supervise", "status", "--all", "--limit", "4097"].as_slice(),
        ] {
            assert!(crate::Cli::try_parse_from(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn roster_page_defaults_to_the_history_limit() {
        assert_eq!(RosterPage::default().limit, Db::ROSTER_HISTORY_LIMIT);
        assert_eq!(
            RosterPage::from_args(Some(5), Some(3)).unwrap(),
            RosterPage {
                limit: 5,
                before: Some(3),
            }
        );
    }
}
