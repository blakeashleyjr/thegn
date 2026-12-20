//! Collecting landed worktrees once their grace period is up.
//!
//! The `when` is [`thegn_core::merge_sweep`]; this is the `what`. Under
//! `on_landed = "expire"` a landed branch keeps its worktree — filed into
//! `merged_folder` — until `merged_ttl_secs` has passed, at which point the sweep
//! attempts verified, non-forced worktree removal. Automatic cleanup retains
//! branch refs and a queue hold until safe atomic branch deletion is established;
//! explicit queue dismissal remains available.
//!
//! Runs only in the requested repository, off-loop, and on demand via
//! `thegn merge sweep` / the `sweep-merged` action. There is deliberately **no
//! timer**: a worktree that comes due while thegn sits idle is collected at the
//! next natural wake, which is the whole point of an idle loop that never polls.

use crate::merge_lifecycle::CleanupOutcome;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use thegn_core::config::{Config, OnLanded};
use thegn_core::db::{Db, MergeQueueRow};
use thegn_core::merge_sweep::{self, MergedEntry};
use thegn_core::notification::Priority;
use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};
use thegn_core::util;

/// Treat database/Git/path diagnostics as text, never terminal instructions.
pub(crate) fn safe_display(value: &str) -> String {
    value
        .chars()
        .take(512)
        .map(|c| {
            if c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                '�'
            } else {
                c
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SweepKept {
    pub(crate) branch: String,
    pub(crate) class: crate::merge_lifecycle::CleanupRefusal,
    pub(crate) reason: String,
}

/// What one sweep did, for the caller to report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Branches whose worktree was removed.
    pub collected: Vec<String>,
    /// Worktree keys actually deleted by successful cleanup bookkeeping.
    pub cleared_rows: Vec<String>,
    /// Branches left alone because their worktree had become dirty again.
    pub kept_dirty: Vec<String>,
    /// Branches whose status snapshot changed during final cleanup validation.
    pub kept_changed: Vec<String>,
    /// Branches removed after admitting ignored-only build state.
    pub discarded_build_state: Vec<String>,
    /// Branches removed after admitting exact Rust-seeded tool state.
    pub discarded_tool_state: Vec<String>,
    /// Branches whose worktree was removed but whose bookkeeping was partial.
    pub collected_partial: Vec<(String, Vec<String>)>,
    /// Branches retained for explicit cleanup after worktree removal.
    pub held_branches: Vec<String>,
    /// Informational notes for held branches, foreign rows, and deferred cleanup retries.
    pub informational: Vec<(String, String)>,
    /// Refused or failed physical cleanup, with an actionable reason.
    pub(crate) kept: Vec<SweepKept>,
    /// Enumeration and sweep-level bookkeeping failures, never "collected".
    pub bookkeeping_errors: Vec<String>,
}

pub(crate) struct SweepNotify {
    pub(crate) refresh_tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    pub(crate) waker: termwiz::terminal::TerminalWaker,
    pub(crate) report_empty: bool,
}

pub(crate) const NOTHING_TO_SWEEP: &str = "merge queue: nothing to sweep";

fn first_retry_deferral_report(worktree: &str, attempts: u32, next_at: i64, now: i64) -> bool {
    static REPORTED: OnceLock<Mutex<HashSet<(String, u32, i64)>>> = OnceLock::new();
    let reported = REPORTED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut reported = reported
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reported.retain(|(_, _, deadline)| *deadline > now);
    reported.insert((worktree.to_string(), attempts, next_at))
}

pub(crate) fn report_lines(report: &SweepReport) -> Vec<(Priority, String)> {
    let mut lines = Vec::new();
    if !report.collected.is_empty() {
        lines.push((
            Priority::Info,
            format!(
                "merge queue: swept {} merged worktree(s): {}",
                report.collected.len(),
                report
                    .collected
                    .iter()
                    .map(|branch| safe_display(branch))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    for (branch, errors) in &report.collected_partial {
        lines.push((
            Priority::Alert,
            format!(
                "merge queue: swept {} with incomplete bookkeeping: {}",
                safe_display(branch),
                errors
                    .iter()
                    .map(|error| safe_display(error))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        ));
    }
    for branch in &report.held_branches {
        lines.push((
            Priority::Info,
            format!(
                "merge queue: worktree previously collected; branch {} and queue evidence retained for explicit cleanup because automatic cleanup cannot atomically prove direct ref identity (THE-596)",
                safe_display(branch)
            ),
        ));
    }
    for (branch, reason) in &report.informational {
        lines.push((
            Priority::Info,
            format!(
                "merge queue: left {} untouched — {}",
                safe_display(branch),
                safe_display(reason)
            ),
        ));
    }
    for branch in &report.kept_dirty {
        lines.push((
            Priority::Alert,
            format!(
                "merge queue: kept {} — edited since landing",
                safe_display(branch)
            ),
        ));
    }
    for branch in &report.kept_changed {
        lines.push((
            Priority::Alert,
            format!(
                "merge queue: kept {} — changed during cleanup",
                safe_display(branch)
            ),
        ));
    }
    for branch in &report.discarded_build_state {
        lines.push((
            Priority::Info,
            format!(
                "merge queue: swept {} (discarded build state)",
                safe_display(branch)
            ),
        ));
    }
    for branch in &report.discarded_tool_state {
        lines.push((
            Priority::Info,
            format!(
                "merge queue: swept {} (discarded seeded tool state)",
                safe_display(branch)
            ),
        ));
    }
    for kept in &report.kept {
        lines.push((
            Priority::Alert,
            format!(
                "merge cleanup: kept {} — {}",
                safe_display(&kept.branch),
                safe_display(&kept.reason)
            ),
        ));
    }
    for error in &report.bookkeeping_errors {
        lines.push((Priority::Alert, safe_display(error)));
    }
    lines
}

pub(crate) fn sweep_json(report: &SweepReport) -> serde_json::Value {
    serde_json::json!({
        "collected": report.collected,
        "collected_partial": report.collected_partial.iter().map(|(branch, errors)| {
            serde_json::json!({"branch": branch, "errors": errors})
        }).collect::<Vec<_>>(),
        "held_branches": report.held_branches,
        "informational": report.informational.iter().map(|(branch, note)| {
            serde_json::json!({"branch": branch, "note": note})
        }).collect::<Vec<_>>(),
        "kept_dirty": report.kept_dirty,
        "kept_changed": report.kept_changed,
        "kept": report.kept.iter().map(|kept| {
            serde_json::json!({
                "branch": kept.branch,
                "class": kept.class.id(),
                "label": kept.class.label(),
                "reason": kept.reason,
            })
        }).collect::<Vec<_>>(),
        "discarded_build_state": report.discarded_build_state,
        "discarded_tool_state": report.discarded_tool_state,
        "cleared_rows": report.cleared_rows,
        "bookkeeping_errors": report.bookkeeping_errors,
        "incomplete": report.is_incomplete(),
        "skipped": serde_json::Value::Null,
        "counts": {
            "collected": report.collected.len(),
            "collected_partial": report.collected_partial.len(),
            "held_branches": report.held_branches.len(),
            "informational": report.informational.len(),
            "kept_dirty": report.kept_dirty.len(),
            "kept_changed": report.kept_changed.len(),
            "kept": report.kept.len(),
            "discarded_build_state": report.discarded_build_state.len(),
            "discarded_tool_state": report.discarded_tool_state.len(),
            "cleared_rows": report.cleared_rows.len(),
            "bookkeeping_errors": report.bookkeeping_errors.len(),
        }
    })
}

pub(crate) fn deliver_toast_lines(
    lines: Vec<(Priority, String)>,
    empty_note: Option<&str>,
    tx: &tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
) -> bool {
    let (message, priority) = if lines.is_empty() {
        let Some(empty_note) = empty_note else {
            return false;
        };
        (empty_note.to_string(), Priority::Info)
    } else {
        let priority = if lines
            .iter()
            .any(|(priority, _)| *priority == Priority::Alert)
        {
            Priority::Alert
        } else {
            Priority::Info
        };
        (
            lines
                .into_iter()
                .map(|(_, line)| line)
                .collect::<Vec<_>>()
                .join("\n"),
            priority,
        )
    };
    match tx.send(crate::hydrate::RefreshKind::Toast { message, priority }) {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(target: "thegn::merge_sweep", %error, "merge sweep toast delivery failed");
            false
        }
    }
}

impl SweepReport {
    pub fn is_empty(&self) -> bool {
        self.collected.is_empty()
            && self.cleared_rows.is_empty()
            && self.kept_dirty.is_empty()
            && self.kept_changed.is_empty()
            && self.discarded_build_state.is_empty()
            && self.discarded_tool_state.is_empty()
            && self.collected_partial.is_empty()
            && self.held_branches.is_empty()
            && self.informational.is_empty()
            && self.kept.is_empty()
            && self.bookkeeping_errors.is_empty()
    }
}

impl SweepReport {
    /// Whether the sweep hit a refusal or an incomplete cleanup.
    pub fn is_incomplete(&self) -> bool {
        !self.kept.is_empty()
            || !self.kept_changed.is_empty()
            || !self.collected_partial.is_empty()
            || !self.bookkeeping_errors.is_empty()
    }
}

fn record_cleanup(
    report: &mut SweepReport,
    entry_branch: &str,
    entry_worktree: &str,
    outcome: crate::merge_lifecycle::CleanupOutcome,
) {
    match outcome {
        CleanupOutcome::Removed {
            discarded_build_state,
            discarded_tool_state,
            branch_held,
            bookkeeping_errors,
            queue_removed,
            ..
        } => {
            if bookkeeping_errors.is_empty() {
                report.collected.push(entry_branch.to_string());
            } else {
                report
                    .collected_partial
                    .push((entry_branch.to_string(), bookkeeping_errors));
            }
            if branch_held {
                report.held_branches.push(entry_branch.to_string());
            }
            if discarded_build_state {
                report.discarded_build_state.push(entry_branch.to_string());
            }
            if discarded_tool_state {
                report.discarded_tool_state.push(entry_branch.to_string());
            }
            if queue_removed {
                report.cleared_rows.push(entry_worktree.to_string());
            }
        }
        CleanupOutcome::KeptDirty => report.kept_dirty.push(entry_branch.to_string()),
        CleanupOutcome::KeptChanged => report.kept_changed.push(entry_branch.to_string()),
        CleanupOutcome::Refused { class, reason } => report.kept.push(SweepKept {
            branch: entry_branch.to_string(),
            class,
            reason: format!("{entry_worktree}: {}: {reason}", class.label()),
        }),
    }
}

/// Landed rows for a target, projected for the expiry check.
///
/// This query is global: repository scoping happens per row in
/// `sweep_with_db`. Only `landed` rows are candidates. Anything still queued,
/// deferred or mid-flight is someone's open work by definition.
fn landed_entries(
    db: &Db,
    target: &str,
) -> anyhow::Result<
    Vec<(
        MergeQueueRow,
        Option<thegn_core::store::MergeEnqueueIdentity>,
    )>,
> {
    Ok(db
        .list_merge_queue_with_enqueue_identity()?
        .into_iter()
        .filter(|(r, _)| r.status == "landed" && r.target_branch == target)
        .collect())
}

/// Prove the branch is on the target before reconstructing the cache identity.
/// A missing/invalid ref is a refusal, including for `--force`; derivation is
/// metadata repair and must never become the merged-ness proof.
fn derive_missing_landed_oid(
    repo_root: &Path,
    branch: &str,
    target: &str,
) -> anyhow::Result<String> {
    let branch_ref = format!("refs/heads/{branch}");
    let target_ref = format!("refs/heads/{target}");
    let branch_tip =
        crate::integrate::resolve_commit_oid(repo_root, &branch_ref).map_err(|reason| {
            anyhow::anyhow!("could not verify the branch is on the target: {reason}")
        })?;
    let target_tip =
        crate::integrate::resolve_commit_oid(repo_root, &target_ref).map_err(|reason| {
            anyhow::anyhow!("could not verify the branch is on the target: {reason}")
        })?;
    match thegn_core::remote::GitLoc::Local(repo_root.to_path_buf()).git_run(
        &["merge-base", "--is-ancestor", &branch_tip, &target_tip],
        &thegn_core::git_run::GitPolicy::read(crate::integrate::DRIVER_SUBPROCESS_TIMEOUT),
        &std::sync::atomic::AtomicBool::new(false),
    ) {
        thegn_core::git_run::GitOutcome::Ok(_) | thegn_core::git_run::GitOutcome::EmptyOk => {}
        thegn_core::git_run::GitOutcome::Exit { code: Some(1), .. } => {
            anyhow::bail!(
                "could not verify the branch is on the target: branch tip is not an ancestor of target"
            )
        }
        reason => {
            anyhow::bail!("could not verify the branch is on the target: {reason}")
        }
    }
    crate::integrate::derive_landed_commit(repo_root, &branch_tip, &target_tip)
}

/// Collect every landed worktree whose grace period has elapsed.
///
/// `force` ignores the clock and collects all of them — the manual "clear
/// merged now" gesture. It does NOT remove a worktree edited after landing.
/// In that case force retires only the landed queue row, leaving the edited
/// worktree and branch for the user to manage.
pub fn sweep(cfg: &Config, repo_root: &Path, force: bool) -> SweepReport {
    let mut report = SweepReport::default();
    if let Some(refusal) = cfg.workspace_overlay_refusal(repo_root) {
        report.bookkeeping_errors.push(format!(
            "sweep skipped for {}: {refusal}",
            repo_root.display()
        ));
        return report;
    }
    let mq = cfg.repo_merge_queue(repo_root);
    // Move is an explicit retention policy. Remove/detach modes reach here
    // only to resume durable failures from their immediate post-land cleanup.
    if matches!(mq.on_landed, OnLanded::Move | OnLanded::Off) {
        return report;
    }
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) => {
            report
                .bookkeeping_errors
                .push(format!("sweep database unavailable: {error}"));
            return report;
        }
    };
    sweep_with_db(cfg, repo_root, force, &db)
}

/// Manual non-expiry row clearing is a short compare-and-delete transaction;
/// retrying or reassigning an item revokes the old UI selection's authority.
pub(crate) fn clear_selected_landed(db: &Db, selected: &[MergeQueueRow]) -> anyhow::Result<usize> {
    db.transaction(|db| {
        let mut current = db.list_merge_queue()?;
        let mut removed = 0;
        for row in selected {
            if row.status == "landed" && current.iter().any(|now| now == row) {
                db.remove_merge_entry_as(&row.worktree, "thegn sweep")?;
                current.retain(|now| now.worktree != row.worktree);
                removed += 1;
            }
        }
        Ok(removed)
    })
}

fn sweep_with_db(cfg: &Config, repo_root: &Path, force: bool, db: &Db) -> SweepReport {
    let mut report = SweepReport::default();
    // THE-515: a refused trusted overlay may have said `on_landed = "move"`;
    // never delete worktrees under the global policy in its place (the
    // selector also forces a keep mode, this names why).
    if let Some(refusal) = cfg.workspace_overlay_refusal(repo_root) {
        report.bookkeeping_errors.push(format!(
            "sweep skipped for {}: {refusal}",
            repo_root.display()
        ));
        return report;
    }
    let mq = cfg.repo_merge_queue(repo_root);
    if matches!(mq.on_landed, OnLanded::Move | OnLanded::Off) {
        return report;
    }
    let target = crate::integrate::resolve_target(&mq, repo_root);
    let rows = match landed_entries(db, &target) {
        Ok(rows) => rows,
        Err(error) => {
            report
                .bookkeeping_errors
                .push(format!("sweep enumeration unavailable: {error}"));
            return report;
        }
    };
    let identity = match crate::merge_lifecycle::repository_identity(repo_root) {
        Ok(identity) => identity,
        Err(error) => {
            report
                .bookkeeping_errors
                .push(format!("sweep repository identity unavailable: {error}"));
            return report;
        }
    };
    let mut entries = Vec::new();
    let now = util::now();
    for (row, enqueue_identity) in &rows {
        let held = merge_sweep::CleanupHold::from_detail(row.error_detail.as_deref()).is_some();
        // Held rows have already completed worktree collection, so their
        // deleted paths cannot establish ownership. Use the repository
        // identity recorded at enqueue instead.
        if held {
            match enqueue_identity {
                Some(enqueue_identity)
                    if Path::new(&enqueue_identity.common_dir) == identity.as_path()
                        && (row.location.is_empty() || row.location == "local") =>
                {
                    match reconcile_held_bookkeeping(db, row) {
                        Ok(true) => {}
                        Ok(false) => report.informational.push((
                            row.branch.clone(),
                            "held cleanup bookkeeping changed or path was reused; left untouched"
                                .into(),
                        )),
                        Err(error) => report.bookkeeping_errors.push(format!(
                            "held cleanup bookkeeping could not be reconciled for {}: {error}",
                            row.worktree
                        )),
                    }
                    if force {
                        report.held_branches.push(row.branch.clone());
                    }
                }
                Some(_) => {}
                None if force => report.informational.push((
                    row.branch.clone(),
                    "repository identity unknown; held row left untouched".into(),
                )),
                None => {}
            }
            continue;
        }
        let retry = merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref());
        if mq.on_landed != OnLanded::Expire
            && retry
                .as_ref()
                .and_then(|retry| retry.action_id.as_deref())
                .is_none()
        {
            continue;
        }
        // A non-local worktree identifier is opaque. Do not pass it to Git or
        // treat it as a filesystem path while trying to infer repository
        // ownership; remote rows cannot be cleaned by this local sweep.
        if !row.location.is_empty() && row.location != "local" {
            if force {
                report.informational.push((
                    row.branch.clone(),
                    "remote/unknown worktree location".into(),
                ));
            } else {
                tracing::debug!(branch = %row.branch, location = %row.location, "landed row has non-local worktree location; leaving it untouched");
            }
            continue;
        }
        // A global queue may contain the same target name in unrelated repos.
        // Unknown/missing worktree identity cannot be safely assigned this
        // repository's policy and must be refused before backfill or cleanup.
        let worktree_path = Path::new(&row.worktree);
        let candidate = match crate::merge_lifecycle::repository_identity(worktree_path) {
            Ok(candidate) => candidate,
            Err(_)
                if !worktree_path.exists()
                    && enqueue_identity.as_ref().is_some_and(|recorded| {
                        Path::new(&recorded.common_dir) == identity.as_path()
                    }) =>
            {
                identity.clone()
            }
            Err(error) => {
                if force {
                    report.informational.push((
                        row.branch.clone(),
                        format!("repository identity unavailable; row left untouched: {error}"),
                    ));
                } else {
                    tracing::debug!(branch = %row.branch, %error, "landed row identity unavailable; leaving it untouched");
                }
                continue;
            }
        };
        if candidate != identity {
            continue;
        }
        match std::fs::canonicalize(&row.worktree) {
            Ok(canonical) if canonical == Path::new(&row.worktree) => {}
            Err(_)
                if !worktree_path.exists()
                    && enqueue_identity.as_ref().is_some_and(|recorded| {
                        Path::new(&recorded.common_dir) == identity.as_path()
                    }) => {}
            Ok(_) | Err(_) => {
                if force {
                    report.kept.push(SweepKept {
                        branch: row.branch.clone(),
                        class: crate::merge_lifecycle::CleanupRefusal::Unsafe,
                        reason: "noncanonical or aliased worktree path; row left untouched".into(),
                    });
                } else {
                    tracing::debug!(branch = %row.branch, worktree = %row.worktree, "landed row has noncanonical or aliased worktree path; leaving it untouched");
                }
                continue;
            }
        }
        if !force
            && let Some(retry) = merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref())
            && !retry.is_due(now)
        {
            if !first_retry_deferral_report(&row.worktree, retry.attempts, retry.next_at, now) {
                continue;
            }
            let remaining = u64::try_from(retry.next_at.saturating_sub(now)).unwrap_or(u64::MAX);
            report.informational.push((
                row.branch.clone(),
                format!(
                    "cleanup deferred after {} refusal(s); next retry in {}",
                    retry.attempts,
                    merge_sweep::humanize_remaining(remaining)
                ),
            ));
            continue;
        }
        entries.push(MergedEntry {
            worktree: row.worktree.clone(),
            branch: row.branch.clone(),
            landed_at: row.updated_at,
        });
    }
    let due: Vec<&MergedEntry> = entries
        .iter()
        .filter(|entry| {
            if force {
                return true;
            }
            let immediate_retry = rows
                .iter()
                .find(|(row, _)| row.worktree == entry.worktree)
                .and_then(|(row, _)| {
                    merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref())
                })
                .is_some_and(|retry| retry.action_id.is_some());
            immediate_retry
                || (mq.on_landed == OnLanded::Expire
                    && merge_sweep::is_due(entry.landed_at, now, mq.merged_ttl_secs))
        })
        .collect();
    for entry in due {
        let snapshot = rows
            .iter()
            .find(|(r, _)| r.worktree == entry.worktree)
            .expect("projected row");
        let mut row = snapshot.0.clone();
        if row.result_oid.as_deref().is_none_or(str::is_empty) {
            let derived = match derive_missing_landed_oid(repo_root, &row.branch, &target) {
                Ok(derived) => derived,
                Err(error) => {
                    report.kept.push(SweepKept {
                        branch: entry.branch.clone(),
                        class: crate::merge_lifecycle::CleanupRefusal::Identity,
                        reason: format!("landed commit identity could not be derived: {error}"),
                    });
                    if !force {
                        record_retry_deferral(
                            db,
                            &row,
                            crate::merge_lifecycle::CleanupRefusal::Identity,
                            &mut report,
                        );
                    }
                    continue;
                }
            };
            match db.backfill_landed_result_oid(&row, &derived) {
                Ok(true) => {}
                Ok(false) => {
                    report.kept.push(SweepKept {
                        branch: entry.branch.clone(),
                        class: crate::merge_lifecycle::CleanupRefusal::Identity,
                        reason: "landed queue row changed during identity backfill".into(),
                    });
                    continue;
                }
                Err(error) => {
                    report.kept.push(SweepKept {
                        branch: entry.branch.clone(),
                        class: crate::merge_lifecycle::CleanupRefusal::Database,
                        reason: format!("landed identity backfill failed: {error}"),
                    });
                    if !force {
                        record_retry_deferral(
                            db,
                            &row,
                            crate::merge_lifecycle::CleanupRefusal::Database,
                            &mut report,
                        );
                    }
                    continue;
                }
            }
            // Backfill changed the compare-and-swap row. If reload itself
            // fails, retry bookkeeping must compare against this post-write
            // snapshot or it will be rejected as stale.
            row.result_oid = Some(derived.clone());
            let reloaded = match db.list_merge_queue() {
                Ok(rows) => rows.into_iter().find(|candidate| {
                    candidate.worktree == row.worktree
                        && candidate.branch == row.branch
                        && candidate.target_branch == row.target_branch
                }),
                Err(error) => {
                    report.kept.push(SweepKept {
                        branch: entry.branch.clone(),
                        class: crate::merge_lifecycle::CleanupRefusal::Database,
                        reason: format!(
                            "landed queue row reload failed after identity backfill: {error}"
                        ),
                    });
                    if !force {
                        record_retry_deferral(
                            db,
                            &row,
                            crate::merge_lifecycle::CleanupRefusal::Database,
                            &mut report,
                        );
                    }
                    continue;
                }
            };
            let Some(reloaded) = reloaded else {
                report.kept.push(SweepKept {
                    branch: entry.branch.clone(),
                    class: crate::merge_lifecycle::CleanupRefusal::Identity,
                    reason: "landed queue row unavailable after identity backfill".into(),
                });
                continue;
            };
            if reloaded.status != "landed"
                || reloaded.result_oid.as_deref() != Some(derived.as_str())
            {
                report.kept.push(SweepKept {
                    branch: entry.branch.clone(),
                    class: crate::merge_lifecycle::CleanupRefusal::Identity,
                    reason: "landed queue row changed after identity backfill".into(),
                });
                continue;
            }
            row = reloaded;
        }
        let Some(landed) = row.result_oid.as_deref().filter(|oid| !oid.is_empty()) else {
            report.kept.push(SweepKept {
                branch: entry.branch.clone(),
                class: crate::merge_lifecycle::CleanupRefusal::Identity,
                reason: "landed commit identity is missing after backfill".into(),
            });
            continue;
        };
        let retry = merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref());
        let delete_branch = retry
            .as_ref()
            .and_then(|retry| retry.action_id.as_deref())
            .is_none_or(|action| action == "remove");
        let outcome = crate::merge_lifecycle::remove_landed_with_config(
            cfg,
            db,
            repo_root,
            &entry.worktree,
            &entry.branch,
            &target,
            Some(landed),
            &row,
            delete_branch,
        );
        if force && matches!(&outcome, &crate::merge_lifecycle::CleanupOutcome::KeptDirty) {
            match retire_dirty_queue_row(db, &row) {
                Ok(true) => report.cleared_rows.push(entry.worktree.clone()),
                Ok(false) => report.bookkeeping_errors.push(format!(
                    "edited-after-land queue row changed before retirement: {}",
                    entry.worktree
                )),
                Err(error) => report.bookkeeping_errors.push(format!(
                    "edited-after-land queue row could not be retired for {}: {error}",
                    entry.worktree
                )),
            }
        }
        if !force && let crate::merge_lifecycle::CleanupOutcome::Refused { class, .. } = &outcome {
            record_retry_deferral(db, &row, *class, &mut report);
        }
        record_cleanup(&mut report, &entry.branch, &entry.worktree, outcome);
    }
    report
}

fn record_retry_deferral(
    db: &Db,
    row: &MergeQueueRow,
    class: crate::merge_lifecycle::CleanupRefusal,
    report: &mut SweepReport,
) {
    let mut retry = merge_sweep::CleanupRetry::after_refusal(
        merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref()),
        util::now(),
    );
    retry.class_id = Some(class.id().to_owned());
    match db.defer_merge_cleanup(row, retry) {
        Ok(true) => {}
        Ok(false) => report.bookkeeping_errors.push(format!(
            "cleanup retry marker was not written for {}: landed row changed or detail is reserved",
            row.worktree
        )),
        Err(error) => report.bookkeeping_errors.push(format!(
            "cleanup retry marker could not be written for {}: {error}",
            row.worktree
        )),
    }
}

/// Finish registry/layout cleanup after physical removal without invoking
/// hooks or touching the filesystem. The path must still be absent and the
/// exact held row must still own this cleanup generation.
fn reconcile_held_bookkeeping(db: &Db, row: &MergeQueueRow) -> anyhow::Result<bool> {
    let _claim = crate::worktree_lifecycle::try_scoped_destroy_path(Path::new(&row.worktree));
    if _claim.is_none() || Path::new(&row.worktree).exists() {
        return Ok(false);
    }
    db.transaction(|db| {
        let current = db
            .list_merge_queue()?
            .into_iter()
            .find(|current| current.worktree == row.worktree);
        if current.as_ref() != Some(row)
            || merge_sweep::CleanupHold::from_detail(row.error_detail.as_deref()).is_none()
        {
            return Ok(false);
        }
        db.del_worktree(&row.worktree)?;
        db.delete_tab_groups_for_worktree_all_sessions(&row.worktree)?;
        Ok(true)
    })
}

/// Retire only a dirty landed row after a forced sweep. The worktree cache and
/// physical directory are deliberately untouched; the row snapshot makes a
/// later queue mutation revoke this operation instead of deleting a new row.
fn retire_dirty_queue_row(db: &Db, expected: &MergeQueueRow) -> anyhow::Result<bool> {
    db.transaction(|db| {
        let current = db
            .list_merge_queue()?
            .into_iter()
            .find(|row| row.worktree == expected.worktree);
        if current.as_ref() != Some(expected) {
            return Ok(false);
        }
        db.remove_merge_entry_as(&expected.worktree, "thegn sweep")?;
        Ok(true)
    })
}

/// Resolve the sweep root from any path inside the repo and sweep it.
/// `None` when the path is not in a git repository.
///
/// The root is the MAIN checkout, never `toplevel`: the startup and post-fold
/// entries are usually handed a LINKED worktree (the launch cwd, the active
/// tab), whose toplevel is the worktree itself. Keying off that resolved the
/// per-repo `[project.*]` layer — and the THE-515 refusal — under the worktree
/// directory's name, so a repo whose block said `on_landed = "move"` had its
/// merged worktrees swept under the global policy instead.
pub(crate) fn sweep_from(cfg: &Config, dir: &Path, force: bool) -> Option<SweepReport> {
    Some(sweep(cfg, &sweep_root(dir)?, force))
}

/// The repository a sweep of `dir` must be keyed by: its MAIN checkout.
/// Off-thread (THE-78): it shells out to git, so it must not run on the
/// pre-first-frame launch path.
pub(crate) fn sweep_root(dir: &Path) -> Option<std::path::PathBuf> {
    crate::integrate::main_checkout(dir)
}

/// Fire-and-forget sweep on a blocking thread — the startup and post-fold entry
/// point. Never on the event loop: it resolves the repo root, stats worktrees
/// and shells out to git. `dir` may be any path inside the repo (the launch dir
/// at startup, an arbitrary worktree path after a fold); a non-repo path is a
/// no-op.
pub fn spawn(cfg: Config, dir: std::path::PathBuf, notify: SweepNotify) {
    tokio::task::spawn_blocking(move || {
        let report = sweep_from(&cfg, &dir, false).unwrap_or_default();
        let lines = report_lines(&report);
        for (priority, line) in &lines {
            match priority {
                Priority::Alert => thegn_core::msg::warn(line),
                _ => thegn_core::msg::info(line),
            }
        }
        if deliver_toast_lines(
            lines,
            notify.report_empty.then_some(NOTHING_TO_SWEEP),
            &notify.refresh_tx,
        ) && let Err(error) = notify.waker.wake()
        {
            tracing::debug!(target: "thegn::merge_sweep", %error, "merge sweep terminal wake failed");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    pub(super) fn local_config() -> Config {
        let mut cfg = Config::default();
        cfg.sandbox.enabled = false;
        cfg
    }

    #[expect(clippy::disallowed_methods)]
    pub(super) fn fixture(
        parent: &Path,
        name: &str,
        db: &Db,
        isolation: &crate::merge_lifecycle::TestIsolation,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = parent.join(name);
        let wt = parent.join(format!("{name}-feature"));
        std::fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            let output = isolation
                .git(&root)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "private fixture"]);
        git(&["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(root.join("tracked"), "keep\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored\n").unwrap();
        git(&["add", "tracked", ".gitignore"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            wt.to_str().unwrap(),
            "main",
        ]);
        db.put_worktree(
            "feature",
            root.to_str().unwrap(),
            wt.to_str().unwrap(),
            "feature",
            None,
            None,
        )
        .unwrap();
        let oid = git(&["rev-parse", "HEAD"]);
        let enqueue_identity = crate::merge_ops::local_enqueue_identity(&wt).unwrap();
        db.enqueue_merge_candidate_with_identity(
            wt.to_str().unwrap(),
            "feature",
            "main",
            &thegn_core::store::MergeCandidate {
                branch_ref: "refs/heads/feature".into(),
                candidate_oid: oid.clone(),
            },
            &enqueue_identity,
        )
        .unwrap();
        db.update_merge_status(wt.to_str().unwrap(), "landed", Some(&oid), None, None)
            .unwrap();
        (root, wt)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "hermetic test git: blocking output is fine in a unit test"
    )]
    #[test]
    fn derive_missing_landed_oid_distinguishes_not_ancestor_from_git_failure() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_at(&parent.join("private.db")).unwrap();
        let (root, worktree) = fixture(&parent, "ancestry", &db, &isolation);

        std::fs::write(worktree.join("new-file"), "new\n").unwrap();
        let output = isolation
            .git(&worktree)
            .args(["-c", "commit.gpgsign=false", "add", "new-file"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = isolation
            .git(&worktree)
            .args(["-c", "commit.gpgsign=false", "commit", "-q", "-m", "new"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let not_ancestor = derive_missing_landed_oid(&root, "feature", "main").unwrap_err();
        assert!(
            not_ancestor
                .to_string()
                .contains("could not verify the branch is on the target")
        );
        assert!(not_ancestor.to_string().contains("not an ancestor"));

        let corrupt = parent.join("corrupt");
        std::fs::create_dir(&corrupt).unwrap();
        std::fs::write(corrupt.join(".git"), "gitdir: /does/not/exist\n").unwrap();
        let git_failure = derive_missing_landed_oid(&corrupt, "feature", "main").unwrap_err();
        assert!(
            git_failure
                .to_string()
                .contains("could not verify the branch is on the target")
        );
        assert!(!git_failure.to_string().contains("not an ancestor"));
    }

    fn seed_unignored(cfg: &Config, worktree: &Path) {
        crate::skill_seed::seed(cfg, worktree, thegn_core::skills::SeedPhase::Create).unwrap();
        let exclude = thegn_core::util::git_common_dir(worktree)
            .join("info")
            .join("exclude");
        let contents = std::fs::read_to_string(&exclude).unwrap_or_default();
        let visible = contents
            .lines()
            .filter(|line| !line.contains(".claude/"))
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        std::fs::write(exclude, visible).unwrap();
    }

    #[test]
    fn shared_database_collects_only_verified_repository_and_reports_actual_removal() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, wt) = fixture(&parent, "one", &db, &isolation);
        let (foreign_root, foreign) = fixture(&parent, "two", &db, &isolation);
        let oid = db
            .list_merge_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == wt.to_str().unwrap())
            .unwrap()
            .result_oid
            .unwrap();
        db.enqueue_merge(root.to_str().unwrap(), "forged-main-row", "main")
            .unwrap();
        db.update_merge_status(root.to_str().unwrap(), "landed", Some(&oid), None, None)
            .unwrap();
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(report.collected, ["feature"]);
        assert_eq!(
            report.kept.len(),
            1,
            "foreign is outside the sweep; forged main is refused"
        );
        assert!(
            report.bookkeeping_errors.is_empty(),
            "the retained branch is policy, not a bookkeeping failure"
        );
        assert_eq!(report.held_branches, ["feature"]);
        assert!(report.cleared_rows.is_empty());
        assert!(!wt.exists());
        assert!(
            root.join("tracked").exists()
                && foreign_root.join("tracked").exists()
                && foreign.join("tracked").exists()
        );
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|r| Path::new(&r.worktree) == foreign));
        assert!(rows.iter().any(|r| Path::new(&r.worktree) == root));
    }

    #[test]
    fn remote_location_is_refused_before_probing_its_worktree_as_a_local_path() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("shared.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root_one, worktree_one) = fixture(&parent, "one", &db, &isolation);
        let (root_two, worktree_two) = fixture(&parent, "two", &db, &isolation);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "DELETE FROM merge_queue WHERE worktree=?1",
            [worktree_two.to_str().unwrap()],
        )
        .unwrap();
        conn.execute(
            "UPDATE merge_queue SET location='remote-placement', worktree=?1 WHERE worktree=?2",
            [
                worktree_two.to_str().unwrap(),
                worktree_one.to_str().unwrap(),
            ],
        )
        .unwrap();
        drop(conn);

        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        let report = sweep_with_db(&cfg, &root_one, true, &db);

        assert!(report.collected.is_empty());
        assert_eq!(report.informational.len(), 1);
        assert_eq!(report.informational[0].0, "feature");
        assert!(
            report.informational[0]
                .1
                .contains("remote/unknown worktree location")
        );
        assert!(!report.is_incomplete());
        assert!(worktree_one.join("tracked").exists());
        assert!(worktree_two.join("tracked").exists());
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].worktree, worktree_two.to_str().unwrap());
        assert_eq!(rows[0].location, "remote-placement");
        assert_eq!(rows[0].status, "landed");
        assert!(root_one.join("tracked").exists() && root_two.join("tracked").exists());

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE merge_queue SET error_detail=?1 WHERE worktree=?2",
            [
                merge_sweep::CleanupHold::BranchRetained.marker(),
                worktree_two.to_str().unwrap(),
            ],
        )
        .unwrap();
        drop(conn);
        let held_report = sweep_with_db(&cfg, &root_one, true, &db);
        assert_eq!(held_report.held_branches, ["feature"]);
        assert!(held_report.kept.is_empty());
        assert!(!held_report.is_incomplete());
    }

    #[test]
    fn forced_sweep_reports_only_held_rows_with_matching_enqueue_repository() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("shared.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root_one, worktree_one) = fixture(&parent, "held-one", &db, &isolation);
        let (_root_two, worktree_two) = fixture(&parent, "held-two", &db, &isolation);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE merge_queue SET branch='repo_one_branch', error_detail=?1 WHERE worktree=?2",
            rusqlite::params![
                merge_sweep::CleanupHold::BranchRetained.marker(),
                worktree_one.to_str().unwrap()
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE merge_queue SET branch='repo_two_branch', error_detail=?1 WHERE worktree=?2",
            rusqlite::params![
                merge_sweep::CleanupHold::BranchRetained.marker(),
                worktree_two.to_str().unwrap()
            ],
        )
        .unwrap();
        drop(conn);

        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        let report = sweep_with_db(&cfg, &root_one, true, &db);

        assert_eq!(report.held_branches, ["repo_one_branch"]);
        assert!(report.informational.is_empty());
        assert!(!report.is_incomplete());
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn missing_landed_identity_is_backfilled_from_a_plain_merge() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, wt) = fixture(&parent, "backfill-merge", &db, &isolation);
        let git = |path: &Path, args: &[&str]| {
            let output = isolation
                .git(path)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        std::fs::write(wt.join("landed.txt"), "landed\n").unwrap();
        git(&wt, &["add", "landed.txt"]);
        git(&wt, &["commit", "-q", "-m", "landed change"]);
        let branch_tip = git(&root, &["rev-parse", "refs/heads/feature"]);
        git(
            &root,
            &["merge", "--no-ff", "-q", "-m", "plain merge", "feature"],
        );
        let merge_oid = git(&root, &["rev-parse", "HEAD"]);
        assert_ne!(branch_tip, merge_oid);
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET result_oid=NULL, queued_at=1, updated_at=1 WHERE worktree=?1",
                [wt.to_str().unwrap()],
            )
            .unwrap();

        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.merge_queue.merged_ttl_secs = 1;
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(report.collected, ["feature"]);
        assert!(report.kept.is_empty(), "{report:?}");
        assert!(!wt.exists());
        assert!(util::git_ok(
            &root,
            &["rev-parse", "--verify", "--quiet", "refs/heads/feature"],
        ));
        assert!(
            db.list_merge_queue()
                .unwrap()
                .iter()
                .any(|row| row.worktree == wt.to_string_lossy())
        );
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn unknown_repository_identity_is_kept_before_landed_identity_backfill() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, wt) = fixture(&parent, "unknown-repository", &db, &isolation);
        std::fs::write(wt.join("landed.txt"), "landed\n").unwrap();
        let output = isolation
            .git(&wt)
            .args(["-c", "core.hooksPath=/dev/null", "add", "landed.txt"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = isolation
            .git(&wt)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "-m",
                "landed",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = isolation
            .git(&root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "plain merge",
                "feature",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let missing = parent.join("no-longer-a-worktree");
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET worktree=?1, result_oid=NULL, queued_at=1, updated_at=1 WHERE worktree=?2",
                rusqlite::params![
                    missing.to_string_lossy().into_owned(),
                    wt.to_string_lossy().into_owned()
                ],
            )
            .unwrap();

        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.merged_ttl_secs = 1;
        cfg.merge_queue.target_branch = "main".into();
        let startup = sweep_with_db(&cfg, &root, false, &db);
        assert!(
            startup.kept.is_empty(),
            "expired unknown row must not nag at startup"
        );
        assert!(startup.collected.is_empty());
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert!(report.collected.is_empty());
        assert!(report.informational.iter().any(|(branch, reason)| {
            branch == "feature" && reason.contains("repository identity unavailable")
        }));
        assert!(!report.is_incomplete());
        assert!(
            db.list_merge_queue().unwrap().iter().any(|row| {
                row.worktree == missing.to_string_lossy().into_owned() && row.result_oid.is_none()
            }),
            "unknown row must remain unchanged and must not be backfilled"
        );
        assert!(wt.exists());
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn aliased_worktree_is_kept_before_landed_identity_backfill() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, wt) = fixture(&parent, "alias", &db, &isolation);
        std::fs::write(wt.join("landed.txt"), "landed\n").unwrap();
        let output = isolation
            .git(&wt)
            .args(["-c", "core.hooksPath=/dev/null", "add", "landed.txt"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = isolation
            .git(&wt)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "-m",
                "landed",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = isolation
            .git(&root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "plain merge",
                "feature",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        let alias = parent
            .join("alias-feature")
            .join("..")
            .join("alias-feature");
        assert_ne!(alias, wt);
        assert_eq!(std::fs::canonicalize(&alias).unwrap(), wt);
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET worktree=?1, result_oid=NULL, queued_at=1, updated_at=1 WHERE worktree=?2",
                rusqlite::params![
                    alias.to_string_lossy().into_owned(),
                    wt.to_string_lossy().into_owned()
                ],
            )
            .unwrap();

        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.merged_ttl_secs = 1;
        cfg.merge_queue.target_branch = "main".into();
        let ordinary = sweep_with_db(&cfg, &root, false, &db);
        assert!(ordinary.collected.is_empty());
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert!(report.collected.is_empty());
        assert!(
            report
                .kept
                .iter()
                .any(|kept| { kept.branch == "feature" && kept.reason.contains("aliased") })
        );
        assert_eq!(
            report.kept[0].class,
            crate::merge_lifecycle::CleanupRefusal::Unsafe
        );
        assert!(wt.exists());
        assert!(
            db.list_merge_queue()
                .unwrap()
                .iter()
                .any(|row| { row.worktree == alias.to_string_lossy() && row.result_oid.is_none() })
        );
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn missing_landed_identity_stays_refused_for_unmerged_branch_even_when_forced() {
        for force in [false, true] {
            let isolation = crate::merge_lifecycle::TestIsolation::new();
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().canonicalize().unwrap();
            let db_path = parent.join("private.db");
            let db = Db::open_at(&db_path).unwrap();
            let (root, wt) = fixture(
                &parent,
                if force {
                    "missing-force"
                } else {
                    "missing-due"
                },
                &db,
                &isolation,
            );
            std::fs::write(wt.join("unmerged.txt"), "unmerged\n").unwrap();
            let output = isolation
                .git(&wt)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "add",
                    "unmerged.txt",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let output = isolation
                .git(&wt)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    "unmerged change",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            rusqlite::Connection::open(&db_path)
                .unwrap()
                .execute(
                    "UPDATE merge_queue SET result_oid=NULL, queued_at=1, updated_at=1 WHERE worktree=?1",
                    [wt.to_str().unwrap()],
                )
                .unwrap();
            let mut cfg = local_config();
            cfg.merge_queue.on_landed = OnLanded::Expire;
            cfg.merge_queue.target_branch = "main".into();
            cfg.merge_queue.merged_ttl_secs = 1;
            let report = sweep_with_db(&cfg, &root, force, &db);
            assert!(report.collected.is_empty(), "force={force}: {report:?}");
            assert!(
                report
                    .kept
                    .iter()
                    .any(|kept| kept.reason.contains("not an ancestor"))
            );
            assert_eq!(
                report.kept[0].class,
                crate::merge_lifecycle::CleanupRefusal::Identity
            );
            assert!(wt.exists());
            assert!(
                db.list_merge_queue()
                    .unwrap()
                    .iter()
                    .any(|row| row.worktree == wt.to_string_lossy() && row.result_oid.is_none())
            );
            if !force {
                let row = db.list_merge_queue().unwrap().remove(0);
                let retry = merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref())
                    .expect("non-forced identity refusal persists retry back-off");
                assert_eq!(retry.attempts, 1);
                let deferred = sweep_with_db(&cfg, &root, false, &db);
                assert!(deferred.kept.is_empty());
                assert!(deferred.informational[0].1.contains("cleanup deferred"));
            }
        }
    }

    #[test]
    fn refused_trusted_overlay_sweeps_nothing() {
        // THE-515: global on_landed = expire, the repo's own block would keep
        // its worktrees, and a stray alias makes that block ambiguous: the
        // sweep must not fall back to the global policy and delete them.
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, wt) = fixture(&parent, "keep", &db, &isolation);
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        let key = thegn_core::workspace_overlay::legacy_key_for_root(&root).unwrap();
        cfg.workspace.insert(key.clone(), Default::default());
        cfg.workspace.insert(key.to_uppercase(), Default::default());
        let before = db.list_merge_queue().unwrap();
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert!(report.collected.is_empty());
        assert!(report.bookkeeping_errors[0].contains("refused"));
        assert!(wt.exists());
        assert_eq!(db.list_merge_queue().unwrap(), before);
    }

    #[test]
    fn startup_sweep_from_a_linked_worktree_resolves_the_main_checkout() {
        // THE-515 / F2: the startup and post-fold entries are handed a LINKED
        // worktree. Keying the per-repo layer off its directory name missed
        // the repo's `[project.*]` block entirely — here, the refusal — and
        // swept under the global `expire`.
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, wt) = fixture(&parent, "linked", &db, &isolation);
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        let key = thegn_core::workspace_overlay::legacy_key_for_root(&root).unwrap();
        let bound = thegn_core::config::WorkspaceConfig {
            repo_path: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        };
        cfg.workspace.insert(key.clone(), bound);
        cfg.workspace.insert(key.to_uppercase(), Default::default());

        // The entry resolves the MAIN checkout from a linked worktree. The old
        // `toplevel` resolution returned `wt` itself, whose directory name is
        // not the repository's key — so the refusal below was never computed.
        let resolved = sweep_root(&wt).expect("inside a git repository");
        assert_eq!(resolved, root);

        let report = sweep_with_db(&cfg, &resolved, true, &db);
        assert!(report.collected.is_empty());
        assert!(
            report
                .bookkeeping_errors
                .iter()
                .any(|e| e.contains("refused")),
            "{:?}",
            report.bookkeeping_errors
        );
        assert!(wt.exists());
        // (Keying by `wt` instead — the old behaviour — makes the block
        // invisible and sweeps under the global `expire`; not asserted here
        // because it would delete the worktree this test still needs.)
        // Without the stray alias the repository's own policy applies again.
        cfg.workspace.remove(&key.to_uppercase());
        let report = sweep_with_db(&cfg, &resolved, true, &db);
        assert_eq!(report.collected, ["feature"]);
        assert!(!wt.exists());
    }

    #[test]
    fn dirty_conflicted_claim_and_wrong_target_rows_keep_safe_state() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, wt) = fixture(&parent, "dirty", &db, &isolation);
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        std::fs::write(wt.join("untracked"), "private user content").unwrap();
        let before = db.list_merge_queue().unwrap();
        let claim = crate::worktree_lifecycle::try_scoped_destroy_path(&wt).unwrap();
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert!(report.collected.is_empty());
        assert_eq!(report.kept.len(), 1);
        assert_eq!(db.list_merge_queue().unwrap(), before);
        drop(claim);
        cfg.merge_queue.target_branch = "other".into();
        assert!(sweep_with_db(&cfg, &root, true, &db).is_empty());
        assert_eq!(db.list_merge_queue().unwrap(), before);
        cfg.merge_queue.target_branch = "main".into();
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert!(report.collected.is_empty());
        assert_eq!(report.kept_dirty, ["feature"]);
        assert!(report.bookkeeping_errors.is_empty());
        assert!(report.cleared_rows.contains(&before[0].worktree));
        assert!(db.list_merge_queue().unwrap().is_empty());
        assert_eq!(
            std::fs::read_to_string(wt.join("untracked")).unwrap(),
            "private user content"
        );
    }

    #[test]
    fn landed_worktree_status_matrix_respects_expiry_and_force_without_discarding_edits() {
        let states = [
            "clean",
            "ignored",
            "seeded",
            "seeded_ignored",
            "seeded_modified",
            "seeded_unknown",
            "seeded_untracked",
            "seeded_tracked",
            "tracked",
            "untracked",
        ];
        for state in states {
            for force in [false, true] {
                let isolation = crate::merge_lifecycle::TestIsolation::new();
                let dir = tempfile::tempdir().unwrap();
                let parent = dir.path().canonicalize().unwrap();
                let db_path = parent.join("private.db");
                let db = Db::open_at(&db_path).unwrap();
                let name = format!("matrix-{state}-{}", if force { "force" } else { "due" });
                let (root, wt) = fixture(&parent, &name, &db, &isolation);
                let mut cfg = local_config();
                cfg.merge_queue.on_landed = OnLanded::Expire;
                cfg.merge_queue.target_branch = "main".into();
                cfg.merge_queue.merged_ttl_secs = 1;
                match state {
                    "clean" => {}
                    "ignored" => {
                        std::fs::write(wt.join("ignored"), "build output\n").unwrap();
                    }
                    "seeded" => seed_unignored(&cfg, &wt),
                    "seeded_ignored" => {
                        crate::skill_seed::seed(&cfg, &wt, thegn_core::skills::SeedPhase::Create)
                            .unwrap();
                    }
                    "seeded_modified" => {
                        seed_unignored(&cfg, &wt);
                        std::fs::write(
                            wt.join(".claude/skills/mq/SKILL.md"),
                            "user-edited skill\n",
                        )
                        .unwrap();
                    }
                    "seeded_unknown" => {
                        seed_unignored(&cfg, &wt);
                        std::fs::write(wt.join(".claude/skills/mq/notes.md"), "user-owned\n")
                            .unwrap();
                    }
                    "seeded_untracked" => {
                        seed_unignored(&cfg, &wt);
                        std::fs::write(wt.join("user-file"), "user work\n").unwrap();
                    }
                    "seeded_tracked" => {
                        seed_unignored(&cfg, &wt);
                        std::fs::write(wt.join("tracked"), "user edit\n").unwrap();
                    }
                    "tracked" => {
                        std::fs::write(wt.join("tracked"), "edited user work\n").unwrap();
                    }
                    "untracked" => {
                        std::fs::write(wt.join("untracked"), "new user work\n").unwrap();
                    }
                    _ => unreachable!(),
                }
                rusqlite::Connection::open(&db_path)
                    .unwrap()
                    .execute("UPDATE merge_queue SET queued_at=1, updated_at=1", [])
                    .unwrap();
                let before = db.list_merge_queue().unwrap();
                let report = sweep_with_db(&cfg, &root, force, &db);
                let removable = matches!(state, "clean" | "ignored" | "seeded" | "seeded_ignored");
                if removable {
                    assert_eq!(report.collected, ["feature"], "{state}, force={force}");
                    assert!(!wt.exists(), "{state}, force={force}");
                    assert!(report.kept_dirty.is_empty());
                    assert!(report.kept_changed.is_empty());
                    assert_eq!(
                        report.discarded_build_state,
                        if matches!(state, "ignored" | "seeded_ignored") {
                            vec!["feature".to_string()]
                        } else {
                            Vec::<String>::new()
                        },
                        "{state}, force={force}"
                    );
                    assert_eq!(
                        report.discarded_tool_state,
                        if state == "seeded" {
                            vec!["feature".to_string()]
                        } else {
                            Vec::<String>::new()
                        },
                        "{state}, force={force}"
                    );
                    assert_eq!(db.list_merge_queue().unwrap().len(), 1);
                    assert!(db.worktree_record(wt.to_str().unwrap()).unwrap().is_none());
                } else {
                    assert!(report.collected.is_empty(), "{state}, force={force}");
                    let ordinary_dirty = matches!(
                        state,
                        "tracked" | "untracked" | "seeded_tracked" | "seeded_untracked"
                    );
                    if ordinary_dirty {
                        assert_eq!(report.kept_dirty, ["feature"], "{state}, force={force}");
                        assert!(report.kept.is_empty(), "{state}, force={force}");
                    } else {
                        assert!(report.kept_dirty.is_empty(), "{state}, force={force}");
                        assert_eq!(report.kept.len(), 1, "{state}, force={force}");
                    }
                    assert!(report.kept_changed.is_empty());
                    assert!(report.discarded_build_state.is_empty());
                    assert!(report.discarded_tool_state.is_empty());
                    assert!(wt.exists(), "{state}, force={force}");
                    let after = db.list_merge_queue().unwrap();
                    if ordinary_dirty && force {
                        assert!(after.is_empty(), "forced dirty row must be retired");
                        assert_eq!(report.cleared_rows, vec![wt.to_string_lossy().into_owned()]);
                        assert!(!report.is_incomplete(), "dirty retention is policy");
                    } else if ordinary_dirty || force {
                        assert_eq!(after, before, "{state}, force={force}");
                    } else {
                        let retry = merge_sweep::CleanupRetry::from_detail(
                            after[0].error_detail.as_deref(),
                        )
                        .expect("cleanup refusal records retry marker");
                        assert_eq!(retry.attempts, 1, "{state}, force={force}");
                        assert_eq!(
                            retry.class_id.as_deref(),
                            Some(report.kept[0].class.id()),
                            "{state}, force={force}"
                        );
                        assert!(retry.next_at > util::now(), "{state}, force={force}");
                        let mut expected = before[0].clone();
                        expected.error_detail = after[0].error_detail.clone();
                        assert_eq!(after, [expected], "{state}, force={force}");
                    }
                    assert!(db.worktree_record(wt.to_str().unwrap()).unwrap().is_some());
                }
            }
        }
    }

    #[test]
    fn sweep_hook_veto_is_retryable() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, worktree) = fixture(&parent, "fault-hook", &db, &isolation);
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.merge_queue.merged_ttl_secs = 1;
        cfg.hooks.pre_destroy = vec![thegn_core::hooks::HookEntry::Spec(
            thegn_core::hooks::HookEntrySpec {
                command: "exit 17".into(),
                wait: Some(true),
                timeout_secs: Some(2),
                on_failure: Some(thegn_core::hooks::HookFailure::Block),
            },
        )];

        let (removed, message) = crate::worktree_lifecycle::destroy_one_checked(
            &cfg,
            &root,
            &worktree,
            "feature",
            "fault-hook",
            false,
            false,
            thegn_core::hooks::HookExecutionMode::User,
            Some(&db),
            &|| Ok(()),
            None,
            None,
        );
        assert!(!removed);
        assert!(message.contains("hook failed"));
        assert!(worktree.exists());
        let row = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(row.status, "landed");

        cfg.hooks.pre_destroy.clear();
        let resumed = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(resumed.collected, ["feature"]);
        assert!(!worktree.exists());
    }

    #[test]
    fn sweep_git_remove_failure_is_retryable() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, worktree) = fixture(&parent, "fault-remove", &db, &isolation);
        let lock = thegn_core::util::git_common_dir(&root).join("thegn-git.lock");
        std::fs::create_dir(&lock).unwrap();
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.merge_queue.merged_ttl_secs = 1;

        let refused = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(refused.kept.len(), 1);
        assert_eq!(
            refused.kept[0].class,
            crate::merge_lifecycle::CleanupRefusal::Removal
        );
        assert!(worktree.exists());
        std::fs::remove_dir(&lock).unwrap();

        let resumed = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(resumed.collected, ["feature"]);
        assert!(!worktree.exists());
    }

    #[test]
    fn sweep_branch_action_failure_is_retry_safe() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, worktree) = fixture(&parent, "fault-branch", &db, &isolation);
        seed_persisted_layout(&db, worktree.to_str().unwrap());
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER deny_cleanup_hold BEFORE UPDATE OF error_detail ON merge_queue
                 WHEN NEW.error_detail = 'thegn-cleanup-hold:v1:branch-retained'
                 BEGIN SELECT RAISE(ABORT, 'injected branch action failure'); END;",
            )
            .unwrap();
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.merge_queue.merged_ttl_secs = 1;

        let failed = sweep_with_db(&cfg, &root, true, &db);
        assert!(failed.collected.is_empty());
        assert_eq!(failed.collected_partial.len(), 1);
        assert!(
            failed.collected_partial[0]
                .1
                .iter()
                .any(|error| error.contains("injected branch action failure"))
        );
        assert!(
            !worktree.exists(),
            "physical cleanup completed before branch hold"
        );
        assert_eq!(db.list_merge_queue().unwrap().len(), 1);

        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("DROP TRIGGER deny_cleanup_hold")
            .unwrap();
        let resumed = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(resumed.held_branches, ["feature"]);
        assert_eq!(db.list_merge_queue().unwrap().len(), 1);
        assert!(
            db.worktree_record(worktree.to_str().unwrap())
                .unwrap()
                .is_none()
        );
        let layout_rows: i64 = rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM tab_groups WHERE worktree=?1",
                [worktree.to_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(layout_rows, 0);
    }

    #[test]
    fn sweep_database_write_failure_is_retry_safe() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, worktree) = fixture(&parent, "fault-db", &db, &isolation);
        seed_persisted_layout(&db, worktree.to_str().unwrap());
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER deny_worktree_delete BEFORE DELETE ON worktrees
                 BEGIN SELECT RAISE(ABORT, 'injected database write failure'); END;",
            )
            .unwrap();
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.merge_queue.merged_ttl_secs = 1;

        let failed = sweep_with_db(&cfg, &root, true, &db);
        assert!(failed.collected.is_empty());
        assert_eq!(failed.collected_partial.len(), 1);
        assert!(
            failed.collected_partial[0]
                .1
                .iter()
                .any(|error| error.contains("injected database write failure"))
        );
        assert!(!worktree.exists());
        assert_eq!(db.list_merge_queue().unwrap().len(), 1);

        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("DROP TRIGGER deny_worktree_delete")
            .unwrap();
        let resumed = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(resumed.held_branches, ["feature"]);
        assert!(resumed.informational.is_empty());
        assert_eq!(db.list_merge_queue().unwrap().len(), 1);
        assert!(
            db.worktree_record(worktree.to_str().unwrap())
                .unwrap()
                .is_none()
        );
        let layout_rows: i64 = rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM tab_groups WHERE worktree=?1",
                [worktree.to_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(layout_rows, 0);
    }

    fn seed_persisted_layout(db: &Db, worktree: &str) {
        use thegn_core::models::{GroupTabRow, TabGroupRow};
        for (session, name) in [("layout-a", "app/feature"), ("layout-b", "other/feature")] {
            db.put_tab_group(
                session,
                &TabGroupRow {
                    name: name.into(),
                    kind: "branch".into(),
                    worktree: worktree.into(),
                    ordinal: 0,
                    active_tab: 0,
                },
            )
            .unwrap();
            db.put_group_tab(
                session,
                &GroupTabRow {
                    group_name: name.into(),
                    ordinal: 0,
                    title: "1".into(),
                    pane_tree: r#"{"leaf":0}"#.into(),
                    focused_pane: 0,
                    pane_cwds: String::new(),
                    pane_cmds: String::new(),
                    pane_sessions: String::new(),
                    scrollback_snapshot: String::new(),
                },
            )
            .unwrap();
        }
    }

    pub(super) fn age_landed_row(db_path: &Path, worktree: &str) {
        rusqlite::Connection::open(db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET queued_at=1, updated_at=1 WHERE worktree=?1",
                [worktree],
            )
            .unwrap();
    }

    #[test]
    fn persisted_layout_is_deleted_for_every_session_after_collection() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().canonicalize().unwrap();
            let db_path = parent.join("private.db");
            let db = Db::open_at(&db_path).unwrap();
            let (root, wt) = fixture(&parent, "layout", &db, &isolation);
            let path = wt.to_str().unwrap();
            seed_persisted_layout(&db, path);
            age_landed_row(&db_path, path);

            let mut cfg = local_config();
            cfg.merge_queue.on_landed = OnLanded::Expire;
            cfg.merge_queue.target_branch = "main".into();
            cfg.merge_queue.merged_ttl_secs = 1;
            let report = sweep_with_db(&cfg, &root, force, &db);

            assert_eq!(report.collected, ["feature"], "force={force}");
            assert!(!wt.exists(), "force={force}");
            assert!(db.groups_for_session("layout-a").unwrap().is_empty());
            assert!(db.groups_for_session("layout-b").unwrap().is_empty());
            assert!(db.group_tabs_for_session("layout-a").unwrap().is_empty());
            assert!(db.group_tabs_for_session("layout-b").unwrap().is_empty());
            assert!(db.worktree_record(path).unwrap().is_none());
            assert_eq!(db.list_merge_queue().unwrap().len(), 1);
        }
    }

    struct SessionLatch(std::path::PathBuf);

    impl Drop for SessionLatch {
        fn drop(&mut self) {
            crate::worktree_lifecycle::release_session_start(&self.0);
        }
    }

    #[test]
    fn live_session_latch_still_refuses_collection_in_both_force_modes() {
        for force in [false, true] {
            let isolation = crate::merge_lifecycle::TestIsolation::new();
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().canonicalize().unwrap();
            let db_path = parent.join("private.db");
            let db = Db::open_at(&db_path).unwrap();
            let (root, wt) = fixture(&parent, "live", &db, &isolation);
            let path = wt.to_str().unwrap();
            seed_persisted_layout(&db, path);
            age_landed_row(&db_path, path);
            assert!(
                crate::worktree_lifecycle::session_start_once(&Config::default(), &wt, None,)
                    .unwrap()
            );
            let _latch = SessionLatch(wt.clone());
            let before = db.list_merge_queue().unwrap();

            let mut cfg = local_config();
            cfg.merge_queue.on_landed = OnLanded::Expire;
            cfg.merge_queue.target_branch = "main".into();
            cfg.merge_queue.merged_ttl_secs = 1;
            let report = sweep_with_db(&cfg, &root, force, &db);

            assert!(report.collected.is_empty(), "force={force}: {report:?}");
            assert_eq!(report.kept.len(), 1, "force={force}");
            assert!(
                report.kept[0]
                    .reason
                    .contains("active session requires explicit cleanup"),
                "force={force}: {report:?}"
            );
            assert!(wt.exists(), "force={force}");
            let after = db.list_merge_queue().unwrap();
            if force {
                assert_eq!(after, before, "force={force}");
            } else {
                let retry =
                    merge_sweep::CleanupRetry::from_detail(after[0].error_detail.as_deref())
                        .expect("refusal records retry marker");
                assert_eq!(retry.attempts, 1);
                assert!(retry.next_at > util::now());
                let mut expected = before[0].clone();
                expected.error_detail = after[0].error_detail.clone();
                assert_eq!(after, [expected]);
            }
            assert_eq!(db.groups_for_session("layout-a").unwrap().len(), 1);
            assert_eq!(db.groups_for_session("layout-b").unwrap().len(), 1);
        }
    }

    #[test]
    fn tenancy_and_nonterminal_dispatch_still_refuse_both_force_modes() {
        for (hold, table) in [("tenancy", "tenancy"), ("dispatch", "dispatch")] {
            for force in [false, true] {
                let isolation = crate::merge_lifecycle::TestIsolation::new();
                let dir = tempfile::tempdir().unwrap();
                let parent = dir.path().canonicalize().unwrap();
                let db_path = parent.join("private.db");
                let db = Db::open_at(&db_path).unwrap();
                let (root, wt) = fixture(&parent, hold, &db, &isolation);
                let path = wt.to_str().unwrap();
                seed_persisted_layout(&db, path);
                age_landed_row(&db_path, path);
                let conn = rusqlite::Connection::open(&db_path).unwrap();
                if table == "tenancy" {
                    conn.execute(
                        "INSERT INTO host_tenancy(sandbox,host_id,worktree,cpu_floor_milli,mem_floor_mb,state,reserved_at) VALUES(?1,'invalid-host-id',?1,0,0,'released',0)",
                        [path],
                    )
                    .unwrap();
                } else {
                    conn.execute(
                        "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status) VALUES('private',?1,'private',0,'running')",
                        [path],
                    )
                    .unwrap();
                }
                let before = db.list_merge_queue().unwrap();

                let mut cfg = local_config();
                cfg.merge_queue.on_landed = OnLanded::Expire;
                cfg.merge_queue.target_branch = "main".into();
                cfg.merge_queue.merged_ttl_secs = 1;
                let report = sweep_with_db(&cfg, &root, force, &db);

                assert!(report.collected.is_empty(), "{hold}, force={force}");
                assert_eq!(report.kept.len(), 1, "{hold}, force={force}");
                assert!(
                    report.kept[0]
                        .reason
                        .contains("runtime tenancy or dispatch ownership"),
                    "{hold}, force={force}: {report:?}"
                );
                assert!(wt.exists(), "{hold}, force={force}");
                let after = db.list_merge_queue().unwrap();
                if force {
                    assert_eq!(after, before, "{hold}, force={force}");
                } else {
                    let retry =
                        merge_sweep::CleanupRetry::from_detail(after[0].error_detail.as_deref())
                            .expect("refusal records retry marker");
                    assert_eq!(retry.attempts, 1, "{hold}, force={force}");
                    assert!(retry.next_at > util::now(), "{hold}, force={force}");
                    let mut expected = before[0].clone();
                    expected.error_detail = after[0].error_detail.clone();
                    assert_eq!(after, [expected], "{hold}, force={force}");
                }
                assert_eq!(db.groups_for_session("layout-a").unwrap().len(), 1);
                assert_eq!(db.groups_for_session("layout-b").unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn fresh_landed_row_waits_for_grace_period_but_force_bypasses_only_the_clock() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, wt) = fixture(&parent, "fresh", &db, &isolation);
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.merge_queue.merged_ttl_secs = 3600;

        let before = db.list_merge_queue().unwrap();
        let waiting = sweep_with_db(&cfg, &root, false, &db);
        assert!(waiting.is_empty());
        assert!(wt.exists());
        assert_eq!(db.list_merge_queue().unwrap(), before);
        assert!(db.worktree_record(wt.to_str().unwrap()).unwrap().is_some());

        let forced = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(forced.collected, ["feature"]);
        assert!(!wt.exists());
        assert_eq!(db.list_merge_queue().unwrap().len(), 1);
        assert!(db.worktree_record(wt.to_str().unwrap()).unwrap().is_none());
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn held_cleanup_survives_refresh_without_repeating_missing_worktree_errors_or_touching_refs() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, wt) = fixture(&parent, "held", &db, &isolation);
        let selected = db.list_merge_queue().unwrap().remove(0);
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        let first = sweep_with_db(&cfg, &root, true, &db);
        assert_eq!(first.collected, ["feature"]);
        assert!(first.cleared_rows.is_empty());
        assert!(!wt.exists());
        let mut held = selected;
        held.error_detail = Some(merge_sweep::CleanupHold::BranchRetained.marker().into());
        assert_eq!(db.list_merge_queue().unwrap(), [held.clone()]);
        // These are the real generic reconciliation/cache-pruning calls.
        db.del_worktree(wt.to_str().unwrap()).unwrap();
        db.del_worktree(wt.to_str().unwrap()).unwrap();
        assert_eq!(db.list_merge_queue().unwrap(), [held]);
        for args in [
            vec!["branch", "victim"],
            vec!["symbolic-ref", "refs/heads/feature", "refs/heads/victim"],
            vec!["symbolic-ref", "refs/heads/main", "refs/heads/victim"],
        ] {
            let out = isolation.git(&root).args(args).output().unwrap();
            assert!(out.status.success());
        }
        let refs = || {
            let out = isolation
                .git(&root)
                .args([
                    "for-each-ref",
                    "--format=%(refname) %(symref) %(objectname)",
                ])
                .output()
                .unwrap();
            assert!(out.status.success());
            out.stdout
        };
        let before = refs();
        assert!(sweep_with_db(&cfg, &root, false, &db).is_empty());
        let forced = sweep_with_db(&cfg, &root, true, &db);
        assert!(forced.collected.is_empty() && forced.cleared_rows.is_empty());
        assert_eq!(forced.held_branches, ["feature"]);
        assert!(forced.kept.is_empty());
        assert!(!forced.is_incomplete());
        assert_eq!(
            refs(),
            before,
            "source, victim and symbolic target all survive"
        );
        assert_eq!(
            db.retry_held_merge_entry(wt.to_str().unwrap()).unwrap(),
            thegn_core::store::MergeRetryOutcome::NotRetryable {
                status: "landed".into()
            }
        );
        let retried = db.list_merge_queue().unwrap().remove(0);
        assert_eq!(retried.status, "landed");
        assert_eq!(
            retried.error_detail.as_deref(),
            Some(merge_sweep::CleanupHold::BranchRetained.marker())
        );
    }

    #[test]
    fn foreign_cached_repository_is_refused_before_teardown() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db = Db::open_memory().unwrap();
        let (root, wt) = fixture(&parent, "one", &db, &isolation);
        let (foreign, _) = fixture(&parent, "two", &db, &isolation);
        db.put_worktree(
            "feature",
            foreign.to_str().unwrap(),
            wt.to_str().unwrap(),
            "feature",
            None,
            None,
        )
        .unwrap();
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        let before = db.list_merge_queue().unwrap();
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert!(report.collected.is_empty());
        assert!(
            report
                .kept
                .iter()
                .any(|kept| kept.reason.contains("cached repository"))
        );
        assert_eq!(db.list_merge_queue().unwrap(), before);
        assert!(wt.join("tracked").exists());
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn malformed_remote_cache_refuses_before_hooks_and_preserves_worktree_refs_queue() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, wt) = fixture(&parent, "malformed", &db, &isolation);
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE worktrees SET location='remote-placement', position='malformed' WHERE worktree=?1",
                [wt.to_str().unwrap()],
            )
            .unwrap();
        // THE-3574: the registry list propagates row decode errors.
        assert!(db.worktrees().is_err(), "exercise malformed legacy row");
        assert!(db.worktree_record(wt.to_str().unwrap()).is_err());
        let refs = || {
            let output = isolation
                .git(&root)
                .args([
                    "for-each-ref",
                    "--format=%(refname) %(objectname)",
                    "refs/heads",
                ])
                .output()
                .unwrap();
            assert!(output.status.success());
            output.stdout
        };
        let before_refs = refs();
        let before_queue = db.list_merge_queue().unwrap();
        let before_contents = std::fs::read(wt.join("tracked")).unwrap();
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.hooks.pre_destroy = vec![thegn_core::hooks::HookEntry::Command(
            "printf ran > cleanup-hook".into(),
        )];
        let report = sweep_with_db(&cfg, &root, true, &db);
        assert!(report.collected.is_empty() && report.cleared_rows.is_empty());
        assert_eq!(report.kept.len(), 1);
        assert!(
            report.kept[0]
                .reason
                .contains("worktree cache identity unavailable")
        );
        assert_eq!(refs(), before_refs);
        assert_eq!(db.list_merge_queue().unwrap(), before_queue);
        assert_eq!(std::fs::read(wt.join("tracked")).unwrap(), before_contents);
        assert!(!wt.join("cleanup-hook").exists());
        assert!(!root.join("cleanup-hook").exists());
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn unknown_resource_metadata_refuses_before_hooks_and_preserves_worktree_refs_queue() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        for kind in [
            "tenancy-key",
            "tenancy-association",
            "dispatch",
            "pending-dispatch",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().canonicalize().unwrap();
            let db_path = parent.join("private.db");
            let db = Db::open_at(&db_path).unwrap();
            let (root, wt) = fixture(&parent, kind, &db, &isolation);
            let fixture_conn = rusqlite::Connection::open(&db_path).unwrap();
            let path = wt.to_str().unwrap();
            match kind {
                "tenancy-key" | "tenancy-association" => {
                    let (sandbox, association) = if kind == "tenancy-key" {
                        (path, "")
                    } else {
                        ("private-reservation", path)
                    };
                    fixture_conn.execute(
                        "INSERT INTO host_tenancy(sandbox,host_id,worktree,cpu_floor_milli,mem_floor_mb,reserved_at) VALUES(?1,'invalid-host-id',?2,0,0,0)",
                        [sandbox, association],
                    ).unwrap();
                }
                _ => {
                    let (active, pending, status) = if kind == "dispatch" {
                        (path, "", "unknown-future-state")
                    } else {
                        ("private-other", path, "done")
                    };
                    fixture_conn.execute(
                        "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status,pending_worktree_path) VALUES('private',?1,'private',0,?2,?3)",
                        [active, status, pending],
                    ).unwrap();
                }
            }
            let refs = || {
                let output = isolation
                    .git(&root)
                    .args([
                        "for-each-ref",
                        "--format=%(refname) %(objectname)",
                        "refs/heads",
                    ])
                    .output()
                    .unwrap();
                assert!(output.status.success());
                output.stdout
            };
            let before_refs = refs();
            let before_queue = db.list_merge_queue().unwrap();
            let mut cfg = local_config();
            cfg.merge_queue.on_landed = OnLanded::Expire;
            cfg.merge_queue.target_branch = "main".into();
            cfg.hooks.pre_destroy = vec![thegn_core::hooks::HookEntry::Command(
                "printf ran > cleanup-hook".into(),
            )];
            let report = sweep_with_db(&cfg, &root, true, &db);
            assert!(
                report.collected.is_empty() && report.cleared_rows.is_empty(),
                "{kind}"
            );
            assert_eq!(report.kept.len(), 1, "{kind}");
            assert!(
                report.kept[0]
                    .reason
                    .contains("runtime tenancy or dispatch ownership"),
                "{kind}: {report:?}"
            );
            assert_eq!(refs(), before_refs, "{kind}");
            assert_eq!(db.list_merge_queue().unwrap(), before_queue, "{kind}");
            assert_eq!(
                std::fs::read(wt.join("tracked")).unwrap(),
                b"keep\n",
                "{kind}"
            );
            assert!(!wt.join("cleanup-hook").exists(), "{kind}");
            assert!(!root.join("cleanup-hook").exists(), "{kind}");
        }
    }

    #[test]
    fn post_admission_unknown_dispatch_stops_removal_after_the_pre_destroy_hook() {
        assert_post_admission_mutation_stops_removal(LateCleanupMutation::UnknownDispatch);
    }

    #[test]
    fn post_admission_malformed_registry_stops_removal_after_the_pre_destroy_hook() {
        assert_post_admission_mutation_stops_removal(LateCleanupMutation::MalformedRegistry);
    }

    #[derive(Clone, Copy)]
    enum LateCleanupMutation {
        UnknownDispatch,
        MalformedRegistry,
    }

    #[expect(clippy::disallowed_methods)]
    fn assert_post_admission_mutation_stops_removal(mutation: LateCleanupMutation) {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, wt) = fixture(&parent, "late-resource", &db, &isolation);
        assert!(db.worktree_record(wt.to_str().unwrap()).unwrap().is_some());
        let before_queue = db.list_merge_queue().unwrap();
        let refs = || {
            let output = isolation
                .git(&root)
                .args([
                    "for-each-ref",
                    "--format=%(refname) %(objectname)",
                    "refs/heads",
                ])
                .output()
                .unwrap();
            assert!(output.status.success());
            output.stdout
        };
        let before_refs = refs();
        let started = parent.join("hook-started");
        let release = parent.join("hook-release");
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.hooks.pre_destroy = vec![thegn_core::hooks::HookEntry::Spec(
            thegn_core::hooks::HookEntrySpec {
                command: format!(
                    "printf started > {}; while [ ! -e {} ]; do sleep 0.01; done",
                    util::sh_quote(&started.to_string_lossy()),
                    util::sh_quote(&release.to_string_lossy()),
                ),
                wait: Some(true),
                // Generous bounds: on a loaded macOS host the sweep can take
                // well over ten seconds to reach the hook. A pass returns early.
                timeout_secs: Some(60),
                on_failure: Some(thegn_core::hooks::HookFailure::Warn),
            },
        )];
        let writer_started = started.clone();
        let writer_release = release.clone();
        let writer_path = wt.to_str().unwrap().to_owned();
        // Scoped ownership joins the writer even if the sweep/assertion panics.
        let report = std::thread::scope(|scope| {
            let writer = std::thread::Builder::new().name("private-late-resource".into())
                .spawn_scoped(scope, move || -> anyhow::Result<()> {
                    struct Release(std::path::PathBuf);
                    impl Drop for Release {
                        fn drop(&mut self) {
                            if let Err(error) = std::fs::write(&self.0, "release") {
                                std::io::Write::write_fmt(
                                    &mut std::io::stderr(),
                                    format_args!("private hook release failed: {error}\n"),
                                )
                                .unwrap_or(()); // Best-effort diagnostic during cleanup/unwind.
                            }
                        }
                    }
                    let _release = Release(writer_release);
                    crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                    while !writer_started.exists() && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    anyhow::ensure!(writer_started.exists(), "pre-destroy rendezvous did not start");
                    let writer_conn = rusqlite::Connection::open(&db_path)?;
                    let changed = match mutation {
                        LateCleanupMutation::UnknownDispatch => writer_conn.execute(
                            "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status) VALUES('private',?1,'private',0,'unknown-after-admission')",
                            [writer_path],
                        )?,
                        // Change only an unrelated decoder field AFTER the real
                        // hook starts. Initial registry admission was valid.
                        LateCleanupMutation::MalformedRegistry => writer_conn.execute(
                            "UPDATE worktrees SET position='malformed-after-admission' WHERE worktree=?1",
                            [writer_path],
                        )?,
                    };
                    anyhow::ensure!(changed == 1, "private mutation did not reach its row");
                    Ok(())
                }).unwrap();
            let report = sweep_with_db(&cfg, &root, true, &db);
            writer.join().unwrap().unwrap();
            report
        });
        assert!(
            started.exists() && release.exists(),
            "the earlier hook really ran"
        );
        assert!(report.collected.is_empty() && report.cleared_rows.is_empty());
        assert_eq!(report.kept.len(), 1);
        match mutation {
            LateCleanupMutation::UnknownDispatch => {
                assert!(
                    report.kept[0]
                        .reason
                        .contains("runtime tenancy or dispatch ownership"),
                    "{report:?}"
                );
                assert!(
                    thegn_core::store::NotificationStore::has_cleanup_dispatch(
                        &db,
                        wt.to_str().unwrap()
                    )
                    .unwrap()
                );
            }
            LateCleanupMutation::MalformedRegistry => {
                let decode_error = db.worktree_record(wt.to_str().unwrap()).unwrap_err();
                assert!(
                    report.kept[0].reason.contains(&decode_error.to_string()),
                    "{report:?}"
                );
                assert!(
                    !thegn_core::store::NotificationStore::has_cleanup_dispatch(
                        &db,
                        wt.to_str().unwrap()
                    )
                    .unwrap()
                );
            }
        }
        assert_eq!(refs(), before_refs);
        assert_eq!(db.list_merge_queue().unwrap(), before_queue);
        assert_eq!(std::fs::read(wt.join("tracked")).unwrap(), b"keep\n");
    }

    #[test]
    fn diagnostics_never_emit_terminal_controls_and_are_bounded() {
        assert_eq!(safe_display("α\u{061c}\u{200e}\u{200f}β"), "α���β");
        assert_eq!(safe_display("a\x1b[31m\n\u{202e}b"), "a�[31m��b");
        assert_eq!(safe_display(&"x".repeat(1000)).len(), 512);
    }

    #[test]
    fn selected_landed_row_cannot_authorize_requeued_or_revoked_cleanup() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        for revoke in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().canonicalize().unwrap();
            let db = Db::open_memory().unwrap();
            let (root, wt) = fixture(&parent, "selected", &db, &isolation);
            let selected = db.list_merge_queue().unwrap().remove(0);
            if revoke {
                db.remove_merge_entry(wt.to_str().unwrap()).unwrap();
            } else {
                db.enqueue_merge(wt.to_str().unwrap(), "feature", "main")
                    .unwrap();
            }
            let before = db.list_merge_queue().unwrap();
            let outcome = crate::merge_lifecycle::remove_landed_with_config(
                &Config::default(),
                &db,
                &root,
                wt.to_str().unwrap(),
                "feature",
                "main",
                selected.result_oid.as_deref(),
                &selected,
                true,
            );
            assert!(
                matches!(outcome, crate::merge_lifecycle::CleanupOutcome::Refused { reason, .. } if reason.contains("selected landed"))
            );
            assert_eq!(db.list_merge_queue().unwrap(), before);
            assert!(wt.join("tracked").exists());
        }
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn refinalized_result_oid_revokes_selected_cleanup_before_hooks() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, wt) = fixture(&parent, "refinalized", &db, &isolation);
        let selected = db.list_merge_queue().unwrap().remove(0);
        let git = |args: &[&str]| {
            let output = isolation
                .git(&root)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        // Both results are real commits, and the old landed commit is still an
        // ancestor of main. Git eligibility cannot mask the stale DB identity.
        git(&[
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "private replacement result",
        ]);
        let replacement = git(&["rev-parse", "HEAD"]);
        assert_ne!(Some(replacement.as_str()), selected.result_oid.as_deref());
        let writer = rusqlite::Connection::open(&db_path).unwrap();
        assert_eq!(
            writer
                .execute(
                    "UPDATE merge_queue SET result_oid=?1 WHERE worktree=?2",
                    [replacement.as_str(), wt.to_str().unwrap()],
                )
                .unwrap(),
            1
        );
        let mut expected = selected.clone();
        expected.result_oid = Some(replacement);
        assert_eq!(db.list_merge_queue().unwrap(), [expected.clone()]);
        let before_refs = git(&[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/heads",
        ]);
        let marker = parent.join("unexpected-pre-destroy");
        let mut cfg = local_config();
        cfg.hooks.pre_destroy = vec![thegn_core::hooks::HookEntry::Command(format!(
            "printf ran > {}",
            util::sh_quote(marker.to_str().unwrap())
        ))];
        let outcome = crate::merge_lifecycle::remove_landed_with_config(
            &cfg,
            &db,
            &root,
            wt.to_str().unwrap(),
            "feature",
            "main",
            selected.result_oid.as_deref(),
            &selected,
            true,
        );
        assert!(
            matches!(outcome, crate::merge_lifecycle::CleanupOutcome::Refused { reason, .. }
            if reason.contains("selected landed queue entry changed"))
        );
        assert!(!marker.exists(), "stale selection reached pre_destroy");
        assert_eq!(std::fs::read(wt.join("tracked")).unwrap(), b"keep\n");
        assert_eq!(
            git(&[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/heads"
            ]),
            before_refs
        );
        // Manual asynchronous clearing must respect the same stale selected
        // value, even though status, branch, timestamps and location all match.
        assert_eq!(clear_selected_landed(&db, &[selected]).unwrap(), 0);
        assert_eq!(db.list_merge_queue().unwrap(), [expected]);
    }

    #[test]
    fn manual_clear_only_deletes_exact_selected_landed_rows() {
        let db = Db::open_memory().unwrap();
        for wt in ["unchanged", "retried", "revoked", "refinalized"] {
            db.enqueue_merge(wt, "feature", "main").unwrap();
            db.update_merge_status(wt, "landed", Some("fixture-oid"), None, None)
                .unwrap();
        }
        let mut selected = db.list_merge_queue().unwrap();
        selected.extend(selected.clone()); // duplicate UI selection must not inflate success
        db.enqueue_merge("retried", "feature", "main").unwrap();
        db.remove_merge_entry("revoked").unwrap();
        db.update_merge_status("refinalized", "landed", Some("new-result"), None, None)
            .unwrap();
        assert_eq!(clear_selected_landed(&db, &selected).unwrap(), 1);
        let remaining = db.list_merge_queue().unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(
            remaining
                .iter()
                .any(|row| row.worktree == "retried" && row.status == "queued")
        );
        assert!(remaining.iter().any(|row| row.worktree == "refinalized"
            && row.status == "landed"
            && row.result_oid.as_deref() == Some("new-result")));
    }

    fn report(collected: &[&str], kept: &[&str]) -> SweepReport {
        SweepReport {
            collected: collected.iter().map(|s| (*s).to_string()).collect(),
            kept_dirty: kept.iter().map(|s| (*s).to_string()).collect(),
            ..SweepReport::default()
        }
    }

    #[test]
    fn cleanup_class_ids_are_stable_and_distinct() {
        let classes = [
            (crate::merge_lifecycle::CleanupRefusal::Database, "database"),
            (crate::merge_lifecycle::CleanupRefusal::Identity, "identity"),
            (
                crate::merge_lifecycle::CleanupRefusal::ClaimBusy,
                "claim_busy",
            ),
            (
                crate::merge_lifecycle::CleanupRefusal::MergeClaimed,
                "merge_claimed",
            ),
            (crate::merge_lifecycle::CleanupRefusal::Unsafe, "unsafe"),
            (crate::merge_lifecycle::CleanupRefusal::Remote, "remote"),
            (
                crate::merge_lifecycle::CleanupRefusal::Resources,
                "resources",
            ),
            (crate::merge_lifecycle::CleanupRefusal::Removal, "removal"),
        ];
        let ids: Vec<_> = classes.iter().map(|(class, _)| class.id()).collect();
        for (class, expected) in classes {
            assert_eq!(class.id(), expected);
        }
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), classes.len());
    }

    #[test]
    fn sweep_json_reports_typed_kept_classes_and_incomplete() {
        let report = SweepReport {
            collected: vec!["a".into()],
            kept_dirty: vec!["d".into()],
            kept: vec![
                SweepKept {
                    branch: "busy".into(),
                    class: crate::merge_lifecycle::CleanupRefusal::ClaimBusy,
                    reason: "busy reason verbatim".into(),
                },
                SweepKept {
                    branch: "removed".into(),
                    class: crate::merge_lifecycle::CleanupRefusal::Removal,
                    reason: "removal reason verbatim".into(),
                },
            ],
            collected_partial: vec![("partial".into(), vec!["write failed".into()])],
            ..SweepReport::default()
        };
        let doc = sweep_json(&report);

        assert_eq!(doc["kept"][0]["class"], "claim_busy");
        assert_eq!(doc["kept"][1]["class"], "removal");
        assert_eq!(doc["kept"][0]["label"], "cleanup already in progress");
        assert_eq!(doc["kept"][1]["label"], "removal failed");
        assert_eq!(doc["kept"][0]["reason"], "busy reason verbatim");
        assert_eq!(doc["kept"][1]["reason"], "removal reason verbatim");
        assert_eq!(doc["collected_partial"][0]["branch"], "partial");
        assert_eq!(doc["collected_partial"][0]["errors"][0], "write failed");
        assert!(doc["incomplete"].as_bool().unwrap());
        assert_eq!(doc["counts"]["collected"], 1);
        assert_eq!(doc["counts"]["collected_partial"], 1);
        assert_eq!(doc["counts"]["kept_dirty"], 1);
        assert_eq!(doc["counts"]["kept"], 2);
        assert!(doc["skipped"].is_null());
        assert!(
            !sweep_json(&SweepReport::default())["incomplete"]
                .as_bool()
                .unwrap()
        );
    }

    #[test]
    fn an_empty_report_is_empty_only_with_neither_list() {
        assert!(SweepReport::default().is_empty());
        assert!(!report(&["a"], &[]).is_empty());
        assert!(!report(&[], &["a"]).is_empty());
        assert!(
            !SweepReport {
                kept: vec![SweepKept {
                    branch: "a".into(),
                    class: crate::merge_lifecycle::CleanupRefusal::Removal,
                    reason: "refused".into(),
                }],
                ..Default::default()
            }
            .is_empty()
        );
        assert!(
            !SweepReport {
                bookkeeping_errors: vec!["unavailable".into()],
                ..Default::default()
            }
            .is_empty()
        );
        assert!(
            !SweepReport {
                collected_partial: vec![("a".into(), vec!["db write failed".into()])],
                ..Default::default()
            }
            .is_empty()
        );
    }

    #[test]
    fn cleanup_outcome_partial_removal_is_not_collected() {
        let mut report = SweepReport::default();
        record_cleanup(
            &mut report,
            "feature",
            "/repo/feature",
            crate::merge_lifecycle::CleanupOutcome::Removed {
                branch_deleted: false,
                queue_removed: false,
                discarded_build_state: false,
                discarded_tool_state: false,
                branch_held: false,
                bookkeeping_errors: vec!["db write failed".into()],
            },
        );

        assert!(report.collected.is_empty());
        assert_eq!(
            report.collected_partial,
            vec![("feature".to_string(), vec!["db write failed".to_string()])]
        );
        assert!(report.bookkeeping_errors.is_empty());
        assert!(report.is_incomplete());
    }

    #[test]
    fn cleanup_outcome_branch_hold_alone_is_collected() {
        let mut sweep_report = SweepReport::default();
        record_cleanup(
            &mut sweep_report,
            "feature",
            "/repo/feature",
            crate::merge_lifecycle::CleanupOutcome::Removed {
                branch_deleted: false,
                queue_removed: false,
                discarded_build_state: false,
                discarded_tool_state: false,
                branch_held: true,
                bookkeeping_errors: Vec::new(),
            },
        );

        assert_eq!(sweep_report.collected, ["feature"]);
        assert_eq!(sweep_report.held_branches, ["feature"]);
        assert!(sweep_report.bookkeeping_errors.is_empty());
        assert!(!sweep_report.is_incomplete());
    }

    #[test]
    fn cleanup_outcome_refusal_is_typed_and_incomplete() {
        let mut sweep_report = SweepReport::default();
        record_cleanup(
            &mut sweep_report,
            "feature",
            "/repo/feature",
            crate::merge_lifecycle::CleanupOutcome::Refused {
                class: crate::merge_lifecycle::CleanupRefusal::ClaimBusy,
                reason: "cleanup is already in progress".into(),
            },
        );

        assert_eq!(sweep_report.kept.len(), 1);
        assert_eq!(sweep_report.kept[0].branch, "feature");
        assert_eq!(
            sweep_report.kept[0].class,
            crate::merge_lifecycle::CleanupRefusal::ClaimBusy
        );
        assert!(
            sweep_report.kept[0]
                .reason
                .contains("cleanup is already in progress")
        );
        assert!(sweep_report.is_incomplete());
        assert!(!report(&[], &["edited"]).is_incomplete());
    }

    /// The sweep is inert in every mode but `expire`, forced or not — under
    /// `move` the worktrees are meant to persist, and under `remove`/`detach`
    /// they were already collected at landing.
    #[test]
    fn only_expire_mode_sweeps() {
        let root = tempfile::tempdir().unwrap();
        for mode in [
            OnLanded::Off,
            OnLanded::Move,
            OnLanded::Detach,
            OnLanded::Remove,
        ] {
            let mut cfg = Config::default();
            cfg.merge_queue.on_landed = mode;
            for force in [false, true] {
                assert!(
                    sweep(&cfg, root.path(), force).is_empty(),
                    "{mode:?} (force={force}) must not sweep"
                );
            }
        }
    }
}

#[cfg(test)]
mod status_route_tests {
    use super::*;
    use crate::hydrate::RefreshKind;

    #[test]
    fn report_lines_keep_every_existing_message_text() {
        let report = SweepReport {
            collected: vec!["one".into(), "two".into()],
            collected_partial: vec![("partial".into(), vec!["bookkeeping".into()])],
            held_branches: vec!["held".into()],
            informational: vec![("untouched".into(), "reason".into())],
            kept_dirty: vec!["dirty".into()],
            kept_changed: vec!["changed".into()],
            discarded_build_state: vec!["build".into()],
            discarded_tool_state: vec!["tool".into()],
            kept: vec![SweepKept {
                branch: "kept".into(),
                class: crate::merge_lifecycle::CleanupRefusal::Removal,
                reason: "refused".into(),
            }],
            bookkeeping_errors: vec!["bookkeeping error".into()],
            ..Default::default()
        };

        assert_eq!(
            report_lines(&report),
            vec![
                (
                    Priority::Info,
                    "merge queue: swept 2 merged worktree(s): one, two".into()
                ),
                (
                    Priority::Alert,
                    "merge queue: swept partial with incomplete bookkeeping: bookkeeping".into()
                ),
                (
                    Priority::Info,
                    "merge queue: worktree previously collected; branch held and queue evidence retained for explicit cleanup because automatic cleanup cannot atomically prove direct ref identity (THE-596)".into()
                ),
                (
                    Priority::Info,
                    "merge queue: left untouched untouched — reason".into()
                ),
                (
                    Priority::Alert,
                    "merge queue: kept dirty — edited since landing".into()
                ),
                (
                    Priority::Alert,
                    "merge queue: kept changed — changed during cleanup".into()
                ),
                (
                    Priority::Info,
                    "merge queue: swept build (discarded build state)".into()
                ),
                (
                    Priority::Info,
                    "merge queue: swept tool (discarded seeded tool state)".into()
                ),
                (
                    Priority::Alert,
                    "merge cleanup: kept kept — refused".into()
                ),
                (Priority::Alert, "bookkeeping error".into()),
            ]
        );

        let cleared_only = SweepReport {
            cleared_rows: vec!["row".into()],
            ..Default::default()
        };
        assert!(report_lines(&cleared_only).is_empty());
    }

    fn receive_toast(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<RefreshKind>,
    ) -> (String, Priority) {
        let msg = rx.try_recv().expect("expected a toast");
        let RefreshKind::Toast { message, priority } = msg else {
            panic!("expected a toast refresh");
        };
        (message, priority)
    }

    #[test]
    fn deliver_sends_one_alert_toast_when_any_line_warns() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RefreshKind>();
        assert!(deliver_toast_lines(
            vec![
                (Priority::Info, "completed".into()),
                (Priority::Alert, "kept dirty".into()),
            ],
            None,
            &tx,
        ));
        assert_eq!(
            receive_toast(&mut rx),
            ("completed\nkept dirty".into(), Priority::Alert)
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn deliver_sends_an_info_toast_for_info_only_lines() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RefreshKind>();
        assert!(deliver_toast_lines(
            vec![(Priority::Info, "completed".into())],
            None,
            &tx,
        ));
        assert_eq!(receive_toast(&mut rx), ("completed".into(), Priority::Info));
    }

    #[test]
    fn deliver_empty_startup_sweep_sends_nothing() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RefreshKind>();
        assert!(!deliver_toast_lines(Vec::new(), None, &tx));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn deliver_empty_interactive_sweep_says_nothing_to_sweep() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<RefreshKind>();
        assert!(deliver_toast_lines(Vec::new(), Some(NOTHING_TO_SWEEP), &tx));
        assert_eq!(
            receive_toast(&mut rx),
            (NOTHING_TO_SWEEP.to_string(), Priority::Info)
        );
    }

    #[test]
    fn deliver_tolerates_a_dropped_receiver() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<RefreshKind>();
        drop(rx);
        assert!(!deliver_toast_lines(
            vec![(Priority::Info, "completed".into())],
            None,
            &tx,
        ));
    }
}

#[cfg(test)]
mod retry_tests {
    use super::tests::{age_landed_row, fixture, local_config};
    use super::*;
    use thegn_core::store::WorktreeAuxStore;

    struct RetryFixture {
        _isolation: crate::merge_lifecycle::TestIsolation,
        _dir: tempfile::TempDir,
        db_path: std::path::PathBuf,
        db: Db,
        root: std::path::PathBuf,
        worktree: std::path::PathBuf,
        cfg: Config,
    }

    fn refused_fixture(name: &str) -> RetryFixture {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, worktree) = fixture(&parent, name, &db, &isolation);
        age_landed_row(&db_path, worktree.to_str().unwrap());
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status) VALUES('private',?1,'private',0,'running')",
                [worktree.to_str().unwrap()],
            )
            .unwrap();
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.merge_queue.merged_ttl_secs = 1;
        RetryFixture {
            _isolation: isolation,
            _dir: dir,
            db_path,
            db,
            root,
            worktree,
            cfg,
        }
    }

    fn clear_dispatch(fixture: &RetryFixture) {
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute("DELETE FROM agent_dispatches", [])
            .unwrap();
    }

    #[test]
    fn cleanup_retry_refused_cleanup_records_marker_and_defers_next_sweep() {
        let fixture = refused_fixture("retry-deferred");
        let before = fixture.db.list_merge_queue().unwrap().remove(0);
        let first = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert_eq!(first.kept.len(), 1);
        let marked = fixture.db.list_merge_queue().unwrap().remove(0);
        let retry = merge_sweep::CleanupRetry::from_detail(marked.error_detail.as_deref())
            .expect("non-claim refusal is durable");
        assert_eq!(retry.attempts, 1);
        assert!(retry.next_at > util::now());
        assert_eq!(
            marked.updated_at, before.updated_at,
            "retry metadata preserves landed clock"
        );

        clear_dispatch(&fixture);
        let second = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert!(second.kept.is_empty());
        assert_eq!(second.informational.len(), 1);
        assert!(second.informational[0].1.contains("cleanup deferred"));
        assert!(!second.is_incomplete());
        assert!(second.collected.is_empty());
        assert!(
            fixture.worktree.exists(),
            "deferred sweep must not run cleanup"
        );

        let repeated = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert!(
            repeated.informational.is_empty(),
            "one retry-window deferral is reported once per worktree and deadline"
        );
    }

    #[test]
    fn cleanup_retry_force_sweep_ignores_the_deferral() {
        let fixture = refused_fixture("retry-force");
        let first = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert_eq!(first.kept.len(), 1);
        clear_dispatch(&fixture);
        let forced = sweep_with_db(&fixture.cfg, &fixture.root, true, &fixture.db);
        assert_eq!(forced.collected, ["feature"]);
        assert!(!fixture.worktree.exists());
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "hermetic test git: blocking output is fine in a unit test"
    )]
    fn immediate_remove_and_detach_failures_resume_with_the_recorded_action() {
        for (name, mode, action) in [
            ("retry-immediate-remove", OnLanded::Remove, "remove"),
            ("retry-immediate-detach", OnLanded::Detach, "detach"),
        ] {
            let fixture = refused_fixture(name);
            clear_dispatch(&fixture);
            let mut cfg = fixture.cfg.clone();
            cfg.merge_queue.on_landed = mode;
            cfg.merge_queue.organize_folders = true;
            let lock = thegn_core::util::git_common_dir(&fixture.root).join("thegn-git.lock");
            std::fs::create_dir(&lock).unwrap();
            let initial = fixture.db.list_merge_queue().unwrap().remove(0);
            crate::merge_lifecycle::apply_landed(
                &cfg.repo_merge_queue(&fixture.root),
                &fixture.db,
                &fixture.root,
                fixture.worktree.to_str().unwrap(),
                "feature",
                initial.result_oid.as_deref().unwrap(),
            );
            let marked = fixture.db.list_merge_queue().unwrap().remove(0);
            let mut retry = merge_sweep::CleanupRetry::from_detail(marked.error_detail.as_deref())
                .expect("failed immediate cleanup retains a retry marker");
            assert_eq!(retry.action_id.as_deref(), Some(action));
            assert_eq!(retry.class_id.as_deref(), Some("removal"));
            retry.next_at = 0;
            rusqlite::Connection::open(&fixture.db_path)
                .unwrap()
                .execute(
                    "UPDATE merge_queue SET error_detail=?1 WHERE worktree=?2",
                    rusqlite::params![retry.marker(), fixture.worktree.to_string_lossy().as_ref()],
                )
                .unwrap();
            let before_retry = fixture.db.list_merge_queue().unwrap().remove(0);
            assert_eq!(before_retry.status, initial.status);
            assert_eq!(before_retry.result_oid, initial.result_oid);
            assert_eq!(before_retry.updated_at, initial.updated_at);
            std::fs::remove_dir(&lock).unwrap();

            let resumed = sweep_with_db(&cfg, &fixture.root, false, &fixture.db);
            assert_eq!(resumed.collected, ["feature"]);
            assert!(resumed.kept.is_empty());
            assert!(!fixture.worktree.exists());
            let branch = fixture
                ._isolation
                .git(&fixture.root)
                .args(["rev-parse", "--verify", "refs/heads/feature"])
                .output()
                .unwrap();
            assert!(branch.status.success(), "both policies retain the branch");
            if action == "remove" {
                let held = fixture.db.list_merge_queue().unwrap().remove(0);
                assert_eq!(
                    merge_sweep::CleanupHold::from_detail(held.error_detail.as_deref()),
                    Some(merge_sweep::CleanupHold::BranchRetained)
                );
                assert_eq!(held.result_oid, before_retry.result_oid);
                assert_eq!(held.updated_at, before_retry.updated_at);
            } else {
                assert!(fixture.db.list_merge_queue().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn cleanup_retry_claim_busy_refusal_records_marker_and_defers_next_sweep() {
        let fixture = refused_fixture("retry-claim-busy");
        clear_dispatch(&fixture);
        let claim = crate::worktree_lifecycle::try_scoped_destroy_path(&fixture.worktree).unwrap();
        let report = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert_eq!(report.kept.len(), 1);
        assert_eq!(
            report.kept[0].class,
            crate::merge_lifecycle::CleanupRefusal::ClaimBusy
        );
        assert!(report.is_incomplete());
        assert!(report.collected.is_empty());
        let row = fixture.db.list_merge_queue().unwrap().remove(0);
        let retry = merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref())
            .expect("claim-busy refusal records retry marker");
        assert_eq!(retry.attempts, 1);
        assert_eq!(retry.class_id.as_deref(), Some("claim_busy"));
        let deferred = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert!(deferred.kept.is_empty());
        assert_eq!(deferred.informational.len(), 1);
        drop(claim);
        let mut due = retry;
        due.next_at = 0;
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET error_detail=?1 WHERE worktree=?2",
                rusqlite::params![due.marker(), fixture.worktree.to_string_lossy().as_ref()],
            )
            .unwrap();
        let before_retry = fixture.db.list_merge_queue().unwrap().remove(0);
        let completed = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert_eq!(completed.collected, ["feature"]);
        assert!(!fixture.worktree.exists());
        let held = fixture.db.list_merge_queue().unwrap().remove(0);
        assert_eq!(held.status, row.status);
        assert_eq!(held.result_oid, row.result_oid);
        assert_eq!(held.updated_at, row.updated_at);
        assert_eq!(before_retry.status, "landed");
        assert_eq!(before_retry.result_oid, row.result_oid);
        assert_eq!(before_retry.updated_at, row.updated_at);
    }

    #[test]
    fn cleanup_retry_merge_claimed_refusal_records_marker_and_defers_next_sweep() {
        let fixture = refused_fixture("retry-merge-claimed");
        clear_dispatch(&fixture);
        let claim = claim_landed_fixture(&fixture);

        let report = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);

        assert_eq!(report.kept.len(), 1);
        assert_eq!(
            report.kept[0].class,
            crate::merge_lifecycle::CleanupRefusal::MergeClaimed
        );
        assert!(report.is_incomplete());
        assert!(report.collected.is_empty());
        let row = fixture.db.list_merge_queue().unwrap().remove(0);
        let retry = merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref())
            .expect("merge-claimed refusal records retry marker");
        assert_eq!(retry.attempts, 1);
        assert_eq!(retry.class_id.as_deref(), Some("merge_claimed"));
        let deferred = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert!(deferred.kept.is_empty());
        assert_eq!(deferred.informational.len(), 1);
        assert!(fixture.worktree.exists());
        let settled = fixture.db.settle_merge_claim_no_child(&claim).unwrap();
        fixture.db.release_merge_claim(&settled).unwrap();
        let mut due = retry;
        due.next_at = 0;
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET error_detail=?1 WHERE worktree=?2",
                rusqlite::params![due.marker(), fixture.worktree.to_string_lossy().as_ref()],
            )
            .unwrap();
        let before_retry = fixture.db.list_merge_queue().unwrap().remove(0);
        let completed = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert_eq!(completed.collected, ["feature"]);
        assert!(!fixture.worktree.exists());
        let held = fixture.db.list_merge_queue().unwrap().remove(0);
        assert_eq!(held.status, row.status);
        assert_eq!(held.result_oid, row.result_oid);
        assert_eq!(held.updated_at, row.updated_at);
        assert_eq!(before_retry.status, "landed");
        assert_eq!(before_retry.result_oid, row.result_oid);
        assert_eq!(before_retry.updated_at, row.updated_at);
    }

    #[test]
    fn claim_loser_retry_metadata_does_not_revoke_active_cleanup_owner() {
        let isolation = crate::merge_lifecycle::TestIsolation::new();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let db_path = parent.join("private.db");
        let db = Db::open_at(&db_path).unwrap();
        let (root, worktree) = fixture(&parent, "claim-loser-owner", &db, &isolation);
        age_landed_row(&db_path, worktree.to_str().unwrap());
        let original = db.list_merge_queue().unwrap().remove(0);
        drop(db);
        let started = parent.join("pre-destroy-started");
        let release = parent.join("pre-destroy-release");
        let hook_count = parent.join("pre-destroy-count");
        let mut cfg = local_config();
        cfg.merge_queue.on_landed = OnLanded::Expire;
        cfg.merge_queue.target_branch = "main".into();
        cfg.merge_queue.merged_ttl_secs = 1;
        cfg.hooks.pre_destroy = vec![thegn_core::hooks::HookEntry::Spec(
            thegn_core::hooks::HookEntrySpec {
                command: format!(
                    "printf x >> '{}'; touch '{}'; while test ! -e '{}'; do sleep 0.01; done",
                    hook_count.display(),
                    started.display(),
                    release.display()
                ),
                wait: Some(true),
                timeout_secs: Some(20),
                on_failure: Some(thegn_core::hooks::HookFailure::Block),
            },
        )];
        let owner_root = root.clone();
        let owner_cfg = cfg.clone();
        let owner_db_path = db_path.clone();
        let owner = std::thread::spawn(move || {
            let owner_db = Db::open_at(&owner_db_path).unwrap();
            sweep_with_db(&owner_cfg, &owner_root, false, &owner_db)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(started.exists(), "owner did not enter pre-destroy hook");

        let loser_db = Db::open_at(&db_path).unwrap();
        let loser = sweep_with_db(&cfg, &root, false, &loser_db);
        assert!(loser.collected.is_empty());
        assert_eq!(loser.kept.len(), 1);
        assert_eq!(
            loser.kept[0].class,
            crate::merge_lifecycle::CleanupRefusal::ClaimBusy
        );
        assert!(
            merge_sweep::CleanupRetry::from_detail(
                loser_db.list_merge_queue().unwrap()[0]
                    .error_detail
                    .as_deref()
            )
            .is_some()
        );

        std::fs::write(&release, "continue").unwrap();
        let owner_report = owner.join().unwrap();
        assert_eq!(owner_report.collected, ["feature"]);
        assert!(!worktree.exists());
        let hook_ran = std::fs::read_to_string(&hook_count).unwrap();
        assert_eq!(hook_ran, "x");
        let held = loser_db.list_merge_queue().unwrap().remove(0);
        assert_eq!(
            merge_sweep::CleanupHold::from_detail(held.error_detail.as_deref()),
            Some(merge_sweep::CleanupHold::BranchRetained)
        );
        let mut late_loser_report = SweepReport::default();
        record_retry_deferral(
            &loser_db,
            &original,
            crate::merge_lifecycle::CleanupRefusal::ClaimBusy,
            &mut late_loser_report,
        );
        assert_eq!(
            merge_sweep::CleanupHold::from_detail(
                loser_db.list_merge_queue().unwrap()[0]
                    .error_detail
                    .as_deref()
            ),
            Some(merge_sweep::CleanupHold::BranchRetained),
            "a stale loser cannot overwrite the completed hold"
        );
        let repeated = sweep_with_db(&cfg, &root, true, &loser_db);
        assert!(repeated.collected.is_empty());
        assert_eq!(std::fs::read_to_string(&hook_count).unwrap(), "x");
    }

    #[test]
    fn cleanup_retry_expired_merge_claim_does_not_block_cleanup() {
        let fixture = refused_fixture("retry-expired-merge-claim");
        clear_dispatch(&fixture);
        let claim = claim_landed_fixture(&fixture);
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET claim_lease_until_ms=1 WHERE worktree=?1",
                [claim.worktree.as_str()],
            )
            .unwrap();

        let report = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);

        assert!(!fixture.worktree.exists());
        assert!(
            !report.kept.iter().any(|entry| {
                entry.class == crate::merge_lifecycle::CleanupRefusal::MergeClaimed
            })
        );
    }

    fn claim_landed_fixture(fixture: &RetryFixture) -> thegn_core::store::MergeClaim {
        let row = fixture
            .db
            .list_merge_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == fixture.worktree.to_string_lossy().as_ref())
            .expect("fixture has a landed queue row");
        let commit = row.result_oid.expect("landed fixture has a result OID");
        let worktree = fixture.worktree.to_string_lossy().into_owned();
        fixture
            .db
            .update_merge_status(&worktree, "queued", None, None, None)
            .unwrap();
        let claim = fixture
            .db
            .admit_merge_claim(&thegn_core::store::MergeClaimRequest {
                worktree: worktree.clone(),
                branch: row.branch,
                repo_root: fixture.root.to_string_lossy().into_owned(),
                target_branch: row.target_branch,
                location: row.location,
                expected_status: "queued".into(),
                lease_until_ms: util::now_ms() + 60_000,
                owner_hint: Some("other-drain".into()),
            })
            .unwrap()
            .expect("claim admitted for fixture row");
        fixture
            .db
            .land_merge_status_claimed(
                &claim,
                &thegn_core::store::MergeStatusFields {
                    result_oid: Some(commit.clone()),
                    ..Default::default()
                },
                &commit,
            )
            .unwrap();
        // Re-admitting the test claim transitions the queue row through
        // `queued` and back to `landed`, which refreshes `updated_at`.
        // Keep the fixture past its cleanup TTL so sweep reaches the claim fence.
        age_landed_row(&fixture.db_path, &worktree);
        claim
    }

    #[test]
    fn cleanup_retry_due_marker_is_retried_and_counts_up() {
        let fixture = refused_fixture("retry-due");
        let report = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert_eq!(report.kept.len(), 1);
        let mut row = fixture.db.list_merge_queue().unwrap().remove(0);
        row.error_detail = Some(
            merge_sweep::CleanupRetry {
                attempts: 1,
                next_at: 0,
                class_id: None,
                action_id: None,
            }
            .marker(),
        );
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET error_detail=?1 WHERE worktree=?2",
                rusqlite::params![row.error_detail, row.worktree],
            )
            .unwrap();
        let next = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert_eq!(next.kept.len(), 1);
        let retry = merge_sweep::CleanupRetry::from_detail(
            fixture.db.list_merge_queue().unwrap()[0]
                .error_detail
                .as_deref(),
        )
        .expect("due refusal advances marker");
        assert_eq!(retry.attempts, 2);
    }

    #[test]
    fn cleanup_retry_deferred_row_does_not_fail_the_sweep() {
        let fixture = refused_fixture("retry-not-due");
        let marker = merge_sweep::CleanupRetry {
            attempts: 1,
            next_at: util::now().saturating_add(300),
            class_id: None,
            action_id: None,
        }
        .marker();
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET error_detail=?1 WHERE worktree=?2",
                rusqlite::params![marker, fixture.worktree.to_str().unwrap()],
            )
            .unwrap();
        clear_dispatch(&fixture);

        let deferred = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert!(deferred.collected.is_empty());
        assert!(deferred.kept.is_empty());
        assert_eq!(deferred.informational.len(), 1);
        assert!(
            deferred.informational[0]
                .1
                .contains("cleanup deferred after 1 refusal(s)")
        );
        assert!(!deferred.is_incomplete());
        assert!(fixture.worktree.exists());
        assert_eq!(
            fixture.db.list_merge_queue().unwrap()[0]
                .error_detail
                .as_deref(),
            Some(marker.as_str()),
            "deferral leaves retry marker unchanged"
        );

        let repeated = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert!(repeated.informational.is_empty());
        assert!(!repeated.is_incomplete());

        let forced = sweep_with_db(&fixture.cfg, &fixture.root, true, &fixture.db);
        assert_eq!(forced.collected, ["feature"]);
        assert!(!fixture.worktree.exists());
    }

    #[test]
    fn cleanup_retry_already_merged_row_is_deferred() {
        let fixture = refused_fixture("retry-already-merged");
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET error_detail='already merged' WHERE worktree=?1",
                [fixture.worktree.to_str().unwrap()],
            )
            .unwrap();

        let report = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        let row = fixture.db.list_merge_queue().unwrap().remove(0);
        let retry = merge_sweep::CleanupRetry::from_detail(row.error_detail.as_deref())
            .expect("ordinary landed detail is replaced by retry metadata");
        assert_eq!(retry.attempts, 1);
        assert!(report.bookkeeping_errors.is_empty());
    }

    #[test]
    #[expect(clippy::disallowed_methods)]
    fn cleanup_retry_missing_landed_identity_derivation_is_deferred() {
        let fixture = refused_fixture("retry-missing-identity");
        std::fs::write(fixture.worktree.join("unmerged-change"), "change\n").unwrap();
        let output = fixture
            ._isolation
            .git(&fixture.worktree)
            .args(["-c", "core.hooksPath=/dev/null", "add", "unmerged-change"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = fixture
            ._isolation
            .git(&fixture.worktree)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=private fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-q",
                "-m",
                "unmerged change",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET result_oid=NULL WHERE worktree=?1",
                [fixture.worktree.to_str().unwrap()],
            )
            .unwrap();
        clear_dispatch(&fixture);

        let first = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert_eq!(first.kept.len(), 1);
        assert_eq!(
            first.kept[0].class,
            crate::merge_lifecycle::CleanupRefusal::Identity
        );
        let marked = fixture.db.list_merge_queue().unwrap().remove(0);
        let retry = merge_sweep::CleanupRetry::from_detail(marked.error_detail.as_deref())
            .expect("identity derivation refusal is retried");
        assert_eq!(retry.attempts, 1);
        assert_eq!(retry.class_id.as_deref(), Some("identity"));

        let deferred = sweep_with_db(&fixture.cfg, &fixture.root, false, &fixture.db);
        assert!(deferred.kept.is_empty());
        assert_eq!(deferred.informational.len(), 1);
        assert!(deferred.informational[0].1.contains("cleanup deferred"));
        assert!(!deferred.is_incomplete());
    }

    #[test]
    fn cleanup_retry_after_identity_backfill_uses_post_backfill_snapshot() {
        let fixture = refused_fixture("retry-backfill-snapshot");
        let mut row = fixture.db.list_merge_queue().unwrap().remove(0);
        row.result_oid = None;
        rusqlite::Connection::open(&fixture.db_path)
            .unwrap()
            .execute(
                "UPDATE merge_queue SET result_oid=NULL WHERE worktree=?1",
                [fixture.worktree.to_str().unwrap()],
            )
            .unwrap();

        let derived = "dddddddddddddddddddddddddddddddddddddddd";
        assert!(
            fixture
                .db
                .backfill_landed_result_oid(&row, derived)
                .unwrap()
        );
        row.result_oid = Some(derived.into());
        assert!(
            fixture
                .db
                .defer_merge_cleanup(
                    &row,
                    merge_sweep::CleanupRetry {
                        attempts: 1,
                        next_at: util::now().saturating_add(60),
                        class_id: Some("database".into()),
                        action_id: None,
                    },
                )
                .unwrap()
        );
        let marked = fixture.db.list_merge_queue().unwrap().remove(0);
        assert!(merge_sweep::CleanupRetry::from_detail(marked.error_detail.as_deref()).is_some());
    }
}
