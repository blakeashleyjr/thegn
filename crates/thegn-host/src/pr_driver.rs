//! The PR-queue driver: refresh each queued pull request, work out what is
//! blocking it, and act — or explain why it didn't.
//!
//! The team-mode counterpart to `crate::merge_driver`, and deliberately the
//! same shape: a synchronous loop that runs **off** the event loop (the CLI
//! calls it directly; the host runs it from `spawn_blocking`), writing status
//! transitions as it goes and reporting each through a `progress` callback the
//! caller uses to print (CLI) or repaint (host).
//!
//! What it does NOT contain is any policy. Every "may we act" question —
//! don't stomp a teammate's push, don't merge unreviewed work, don't touch
//! someone else's PR — is decided by the pure [`thegn_core::pr_queue`] layer and
//! merely executed here. That split is what makes the safety rules testable
//! without a forge.

use std::fmt::Write as _;
use std::path::Path;

use thegn_core::agent_task::{TaskKind, TaskVars};
use thegn_core::config::{Config, PrMergeMethod, PrQueueConfig, PrWatchKind};
use thegn_core::db::{Db, PrQueueRow};
use thegn_core::forge::model::{MergeMethod, ReviewThreadRow, owner_repo_from_url};
use thegn_core::forge::{FetchedPr, Forge, ForgeError, PrRef, RepoRef};
use thegn_core::issue::AgentDispatchStatus;
use thegn_core::pr_queue::{
    self, AgentAdmissionRefusal, Blocker, PrQueueFacts, PrqStatus, QueueAction, QueueRowSnapshot,
};
use thegn_core::pr_review_tasks::{
    ExistingReviewTask, PrReviewTaskContext, ReviewTaskEvent, reconcile_review_tasks,
};
use thegn_core::remote::GitLoc;
use thegn_core::store::{CacheStore, WorktreeAuxStore};

/// One queued pull request to process.
#[derive(Debug, Clone)]
pub(crate) struct PrItem {
    pub key: String,
    pub number: u64,
    /// The queue status word the row had when this pass loaded it.
    pub status: String,
    pub branch: String,
    pub worktree: Option<String>,
    pub agent_attempts: u32,
    pub last_head_oid: Option<String>,
    pub forge: String,
    pub pr_url: Option<String>,
    pub checkout_gen: i64,
}

impl From<&PrQueueRow> for PrItem {
    fn from(r: &PrQueueRow) -> Self {
        PrItem {
            key: r.key.clone(),
            number: r.number,
            status: r.status.clone(),
            branch: r.branch.clone(),
            worktree: r.worktree.clone(),
            agent_attempts: r.agent_attempts,
            last_head_oid: r.last_head_oid.clone(),
            forge: r.forge.clone(),
            pr_url: r.pr_url.clone(),
            checkout_gen: r.checkout_gen,
        }
    }
}

/// One status transition, handed to the caller's `progress` callback (the DB row
/// is already written when this fires).
pub(crate) struct PrStep<'a> {
    pub key: &'a str,
    pub number: u64,
    pub branch: &'a str,
    pub status: &'a str,
    pub detail: &'a str,
}

/// Persist the typed reason a PR-agent dispatch was refused, so the hold
/// outlives the notification that announced it. Best-effort: the refusal is
/// diagnostic state, and the status write + `step` stand on their own.
fn record_admission_refusal(db: &Db, item: &PrItem, head: &str, refusal: &AgentAdmissionRefusal) {
    if let Err(error) = db.record_pr_agent_refusal(&item.key, Some(head), Some(head), refusal) {
        tracing::debug!(%error, "could not persist the PR-agent admission refusal");
    }
}

/// Summary of one pass over the queue.
#[derive(Debug, Default, Clone)]
pub(crate) struct PrOutcome {
    /// Merges confirmed by the forge during this pass, including a merge thegn
    /// requested earlier and a later poll confirmed at the requested head.
    pub merged: Vec<u64>,
    /// Auto-merge was enabled; the forge may merge these after its own rules pass.
    pub auto_merge_armed: Vec<u64>,
    /// The forge accepted the PR into its server-side merge queue.
    pub queued: Vec<u64>,
    /// The forge accepted or may have accepted a merge request, pending confirmation.
    pub merge_requested: Vec<u64>,
    /// The request may have succeeded, but its result could not be confirmed.
    pub merge_unknown: Vec<u64>,
    /// Green and mergeable, held for a human (`merge_mode = "ready"`, or
    /// `own_prs_only` without proof that the viewer authored the PR).
    pub ready: Vec<u64>,
    /// Still blocked; will be re-examined next pass.
    pub blocked: Vec<u64>,
    /// PRs held because their task kind cannot run on this headless platform.
    pub unsupported_headless_platform: Vec<u64>,
    /// Needs a person.
    pub needs_human: Vec<u64>,
    /// Left the queue (merged or closed on the forge).
    pub dropped: Vec<u64>,
    /// Non-fatal problems worth surfacing — an unreachable forge, an agent that
    /// was configured but could not be resolved. Reported rather than swallowed:
    /// "couldn't look" must never read as "nothing to do".
    pub warnings: Vec<String>,
    /// Durable create/revision events for the TUI drain. The worker fills this
    /// only after the roster upsert succeeds; a future automation consumer can
    /// observe the same deduped event without starting a second agent here.
    pub review_events: Vec<(ReviewTaskEvent, bool)>,
}

fn later_poll_confirms_requested_merge(item: &PrItem, state: &str, head: &str) -> bool {
    state.eq_ignore_ascii_case("MERGED")
        && item.status == PrqStatus::Merging.as_str()
        && !head.is_empty()
        && item.last_head_oid.as_deref() == Some(head)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewRefresh {
    NotWatched,
    /// Deep provider data was transiently unavailable. Existing tasks remain
    /// untouched and aggregate review dispatch stays paused for this pass.
    Stale,
    /// A complete snapshot was reconciled. `actionable` distinguishes an empty
    /// provider aggregate from a persistence failure; `has_task` is read back
    /// from the durable roster rather than inferred from a proposed upsert.
    Reconciled {
        actionable: bool,
        has_task: bool,
    },
}

/// Queue rows belonging to one repo, oldest first. A failed queue read is an
/// error, never an empty queue: "couldn't look" must not read as "nothing queued".
pub(crate) fn rows_for_repo(db: &Db, root: &Path) -> anyhow::Result<Vec<PrQueueRow>> {
    let root_s = root.to_string_lossy();
    Ok(db
        .list_pr_queue()?
        .into_iter()
        .filter(|r| r.repo_root == root_s)
        .collect())
}

// --- fetch health: per-row failure backoff ---------------------------------
//
// A forge that is down (or rate-limiting) must not be re-hammered every tick.
// Same shape as `ci_refresh`'s: consecutive failures double the wait, capped,
// and a success clears it. Keyed by row so one unreachable PR never stalls the
// rest of the queue.

/// `key → (consecutive failures, epoch seconds until which to skip)`.
fn health() -> &'static std::sync::Mutex<std::collections::HashMap<String, (u32, i64)>> {
    static H: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, (u32, i64)>>> =
        std::sync::OnceLock::new();
    H.get_or_init(Default::default)
}

/// Whether this row is inside its backoff window.
fn backoff_active(key: &str, now: i64) -> bool {
    health()
        .lock()
        .ok()
        .and_then(|m| m.get(key).map(|(_, until)| now < *until))
        .unwrap_or(false)
}

/// Record a failed fetch and arm the next window. Returns the wait in seconds.
fn record_failure(key: &str, now: i64, poll_secs: u64) -> u64 {
    let Ok(mut m) = health().lock() else { return 0 };
    let e = m.entry(key.to_string()).or_insert((0, 0));
    e.0 = e.0.saturating_add(1);
    let wait = crate::ci_refresh::backoff_secs(e.0, poll_secs);
    e.1 = thegn_core::time_policy::deadline_seconds(now, wait).unwrap_or(i64::MAX);
    wait
}

/// Clear a row's failure state after a good fetch.
fn record_success(key: &str) {
    if let Ok(mut m) = health().lock() {
        m.remove(key);
    }
}

/// Process every queued pull request once.
///
/// Best-effort DB writes throughout (the DB is a cache; the forge is the source
/// of truth), which is why the status writes use `let _ =`.
pub(crate) fn drive_queue(
    cfg: &PrQueueConfig,
    full: &Config,
    forge: &dyn Forge,
    repo_root: &Path,
    db: &Db,
    items: Vec<PrItem>,
    mut progress: impl FnMut(&PrStep),
) -> PrOutcome {
    let mut out = PrOutcome::default();

    // Resolved once per pass, like the merge queue's.
    let agent_cmd = thegn_core::agent_task::resolve_agent(full, &cfg.agent, &cfg.agent_command);
    if agent_cmd.is_none() && !cfg.agent.trim().is_empty() {
        let msg = format!(
            "pr_queue.agent = {:?} matches no [[agents]]/[[tools]] entry; \
             blockers will be reported but not fixed",
            cfg.agent
        );
        tracing::warn!(target: "thegn::prq", "{msg}");
        out.warnings.push(msg);
    }

    for item in items {
        let step = |status: &str, detail: &str, progress: &mut dyn FnMut(&PrStep)| {
            progress(&PrStep {
                key: &item.key,
                number: item.number,
                branch: &item.branch,
                status,
                detail,
            });
        };

        match db.pr_agent_lease_view(&item.key) {
            Ok(Some(view))
                if pr_queue::pr_agent_lease_live(Some(&view), thegn_core::util::now_ms()) =>
            {
                let owner_suffix = match view.owner_hint.as_deref() {
                    Some(hint) => format!(", held by {hint}"),
                    None => String::new(),
                };
                let detail = format!(
                    "PR #{}: a PR agent is running (lease generation {}{}); refresh skipped, agent not dispatched",
                    item.number, view.generation, owner_suffix
                );
                tracing::warn!(target: "thegn::prq", "{detail}");
                out.warnings.push(detail.clone());
                out.blocked.push(item.number);
                step(PrqStatus::AgentRunning.as_str(), &detail, &mut progress);
                continue;
            }
            Err(error) => {
                let detail = format!(
                    "PR #{}: could not read the PR-agent lease ({error}); refresh skipped",
                    item.number
                );
                tracing::warn!(target: "thegn::prq", "{detail}");
                out.warnings.push(detail.clone());
                out.blocked.push(item.number);
                step(PrqStatus::AgentRunning.as_str(), &detail, &mut progress);
                continue;
            }
            Ok(Some(view)) => {
                match crate::pr_agent_lease::reconcile_expired(db, &item.key, item.number, &view) {
                    Ok(Some(warning)) => {
                        tracing::warn!(target: "thegn::prq", "{warning}");
                        out.warnings.push(warning);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let detail = format!(
                            "PR #{}: could not reconcile the expired PR-agent lease ({error}); refresh skipped",
                            item.number
                        );
                        tracing::warn!(target: "thegn::prq", "{detail}");
                        out.warnings.push(detail.clone());
                        out.blocked.push(item.number);
                        step(PrqStatus::AgentRunning.as_str(), &detail, &mut progress);
                        continue;
                    }
                }
            }
            Ok(None) => {}
        }

        // Where to run forge commands: the PR's own worktree when it has one,
        // else the repo root — `gh` only needs *a* checkout of the repo, so a PR
        // with no worktree is still fetchable. `None` location = local.
        let loc = GitLoc::from_db(
            &item
                .worktree
                .clone()
                .unwrap_or_else(|| repo_root.to_string_lossy().into_owned()),
            None,
        );

        if item.forge != forge.id() {
            let detail = format!(
                "queued forge {} differs from resolved forge {}; re-add (rebind) PR #{} to authorize it",
                item.forge,
                forge.id(),
                item.number
            );
            if let Err(error) = db.update_pr_status(
                &item.key,
                PrqStatus::NeedsHuman.as_str(),
                None,
                Some(&detail),
                None,
            ) {
                tracing::debug!(target: "thegn::prq", %error, "could not persist forge mismatch hold");
            }
            tracing::warn!(target: "thegn::prq", "PR #{}: {detail}", item.number);
            out.warnings.push(format!("PR #{}: {detail}", item.number));
            out.needs_human.push(item.number);
            step(PrqStatus::NeedsHuman.as_str(), &detail, &mut progress);
            continue;
        }
        // Still inside a failure window — skip without touching the row, so a
        // forge outage degrades to "stale" rather than to a queue full of
        // "unreachable" notes. Forge mismatches are held before this skip.
        // Read the clock per row: an earlier row's agent run or slow forge
        // call can take minutes, and a pass-start clock would keep expired
        // windows closed and arm new ones already in the past.
        let now = thegn_core::util::now();
        if backoff_active(&item.key, now) {
            continue;
        }
        let fetched = match forge.fetch_pr(&loc, item.number) {
            Ok(f) => f,
            Err(e) => {
                // A fetch failure is a fact about the network, never a verdict
                // about the PR — leave the row's status and last known head
                // alone so `foreign_push` still has something to compare, and
                // let the poller's backoff handle the retry.
                // The request itself may have taken longer than the retry
                // interval. Start the window when the failure is observed so
                // the warning's promised wait begins now.
                let wait = record_failure(&item.key, thegn_core::util::now(), cfg.poll_secs());
                let msg = format!(
                    "PR #{}: {} — retrying in {wait}s",
                    item.number,
                    describe(&e)
                );
                tracing::warn!(target: "thegn::prq", "{msg}");
                // best-effort: cache write: the note is a cache; the status column is never written on a failed fetch
                if let Err(error) = db.update_pr_detail(&item.key, &msg) {
                    tracing::debug!(target: "thegn::prq", %error, "could not persist forge fetch retry note");
                }
                out.warnings.push(msg);
                continue;
            }
        };

        record_success(&item.key);
        if let Err(detail) = pr_queue::attest_pr_identity(
            item.pr_url.as_deref(),
            item.number,
            &fetched.pr.url,
            fetched.pr.number,
        ) {
            if let Err(error) = db.update_pr_status(
                &item.key,
                PrqStatus::NeedsHuman.as_str(),
                None,
                Some(&detail),
                None,
            ) {
                tracing::debug!(target: "thegn::prq", %error, "could not persist PR identity hold");
            }
            tracing::warn!(target: "thegn::prq", "PR #{}: {detail}", item.number);
            out.warnings.push(format!("PR #{}: {detail}", item.number));
            out.needs_human.push(item.number);
            step(PrqStatus::NeedsHuman.as_str(), &detail, &mut progress);
            continue;
        }
        let head = fetched.pr.head_ref_oid.clone();
        let blocker = pr_queue::classify(&fetched.pr, cfg);
        let review_refresh =
            refresh_review_tasks(cfg, forge, repo_root, db, &item, &fetched, &mut out);

        // A head thegn didn't produce means a teammate pushed. When
        // `pause_on_foreign_push` is off, the attempt budget can refill so a
        // long-lived PR does not stay stuck. With the pause enabled, preserve
        // the budget while we stop rather than race whoever is working in there.
        let moved = pr_queue::foreign_push(item.last_head_oid.as_deref(), &head);
        let mut attempts = item.agent_attempts;
        if moved
            && !cfg.pause_on_foreign_push
            && pr_queue::attempts_reset(item.last_head_oid.as_deref(), &head, cfg)
        {
            attempts = 0;
            if let Err(error) = db.set_pr_agent_attempts(&item.key, 0) {
                tracing::debug!(target: "thegn::prq", %error, "could not persist PR agent budget reset after head change");
            }
        }

        let facts = PrQueueFacts {
            worktree: item.worktree.clone(),
            // Let a pause-enabled foreign head reach the foreign-push hold
            // even when its preserved budget is exhausted; no dispatch can
            // pass the hold, and the persisted attempt count stays unchanged.
            agent_attempts: if moved && cfg.pause_on_foreign_push {
                0
            } else {
                attempts
            },
            last_head_oid: item.last_head_oid.clone(),
            is_own: true, // fresh shared admission runs before any dispatch side effect
            agent_available: agent_cmd.is_some(),
        };

        let action = suppress_aggregate_review_dispatch(
            pr_queue::decide(&blocker, &facts, cfg),
            &blocker,
            review_refresh,
        );

        // The foreign-push guard applies only where it means something: we are
        // about to *write*. Merging a PR someone else advanced is fine (it is
        // still green); pushing over them is not.
        let action = pr_queue::pause_for_foreign_push(action, moved, cfg);

        match action {
            QueueAction::Drop => {
                let confirmed_later =
                    later_poll_confirms_requested_merge(&item, &fetched.pr.state, &head);
                let status = if fetched.pr.state.eq_ignore_ascii_case("MERGED") {
                    PrqStatus::Merged
                } else {
                    PrqStatus::Closed
                };
                let persisted_detail = if confirmed_later {
                    "merged (confirmed on a later poll)".to_owned()
                } else {
                    format!("{} on the forge", status.as_str())
                };
                // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                let _ = db.update_pr_status(
                    &item.key,
                    status.as_str(),
                    Some(blocker.as_str()),
                    Some(&persisted_detail),
                    Some(&head),
                );
                step(
                    status.as_str(),
                    if confirmed_later {
                        &persisted_detail
                    } else {
                        ""
                    },
                    &mut progress,
                );
                if confirmed_later {
                    out.merged.push(item.number);
                } else {
                    out.dropped.push(item.number);
                }
            }

            QueueAction::Wait => {
                let status = PrqStatus::for_blocker(&blocker);
                let detail = blocker_detail(&blocker, &fetched);
                // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                let _ = db.update_pr_status(
                    &item.key,
                    status.as_str(),
                    Some(blocker.as_str()),
                    Some(&detail),
                    Some(&head),
                );
                step(status.as_str(), &detail, &mut progress);
                if !matches!(blocker, Blocker::None) {
                    out.blocked.push(item.number);
                }
            }

            QueueAction::MarkReady => {
                // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                let _ = db.update_pr_status(
                    &item.key,
                    PrqStatus::Ready.as_str(),
                    Some(blocker.as_str()),
                    Some("green and mergeable"),
                    Some(&head),
                );
                step(
                    PrqStatus::Ready.as_str(),
                    "green and mergeable",
                    &mut progress,
                );
                out.ready.push(item.number);
            }

            QueueAction::EnableAutoMerge | QueueAction::Merge => {
                let direct = matches!(action, QueueAction::Merge);
                let method = merge_method(cfg.merge_method);
                // Establish the own-PR admission result before checking the
                // independent head-fencing capability. An unprovable PR is
                // ready for its author to merge manually.
                let merge_proof = match crate::pr_authorship::acquire_merge(
                    cfg.own_prs_only,
                    forge,
                    &loc,
                    &item.forge,
                    item.number,
                    &fetched.pr,
                ) {
                    Ok(proof) => proof,
                    Err(reason) => {
                        hold_unmerged_ready(
                            db,
                            &item,
                            &blocker,
                            &head,
                            reason,
                            &mut out,
                            &mut progress,
                        );
                        continue;
                    }
                };
                if !forge.caps().merge_expected_head {
                    let detail = "this forge cannot fence a merge to the reviewed head (`merge_expected_head`); merge it yourself or enable a forge that can".to_string();
                    if let Err(error) = db.update_pr_status(
                        &item.key,
                        PrqStatus::NeedsHuman.as_str(),
                        None,
                        Some(&detail),
                        None,
                    ) {
                        tracing::debug!(target: "thegn::prq", %error, "could not persist the head-fence capability hold");
                    }
                    out.warnings.push(format!("PR #{}: {detail}", item.number));
                    out.needs_human.push(item.number);
                    step(PrqStatus::NeedsHuman.as_str(), &detail, &mut progress);
                    continue;
                }
                let fresh = match reattest(db, forge, &loc, &item, &fetched) {
                    Ok(fresh) => fresh,
                    Err(refusal) => {
                        let (status, detail, needs_human) =
                            reattest_hold(db, &item, &refusal, "merge");
                        out.warnings.push(format!("PR #{}: {detail}", item.number));
                        if needs_human {
                            out.needs_human.push(item.number);
                        } else {
                            out.blocked.push(item.number);
                        }
                        step(status.as_str(), &detail, &mut progress);
                        continue;
                    }
                };
                let fresh_blocker = pr_queue::classify(&fresh, cfg);
                if fresh_blocker != Blocker::None {
                    let status = PrqStatus::for_blocker(&fresh_blocker);
                    let detail = format!("merge held: {}", fresh_blocker.as_str());
                    if let Err(error) = db.update_pr_status(
                        &item.key,
                        status.as_str(),
                        Some(fresh_blocker.as_str()),
                        Some(&detail),
                        Some(&fresh.head_ref_oid),
                    ) {
                        tracing::debug!(target: "thegn::prq", %error, "could not persist fresh merge blocker");
                    }
                    out.warnings.push(format!("PR #{}: {detail}", item.number));
                    if matches!(fresh_blocker, Blocker::Closed) {
                        out.dropped.push(item.number);
                    } else {
                        out.blocked.push(item.number);
                    }
                    step(status.as_str(), &detail, &mut progress);
                    continue;
                }
                // Fence the merge admission against a hold that arrived after
                // re-attestation but before this durable transition.
                match db.update_pr_status_if_unsettled(
                    &item.key,
                    PrqStatus::Merging.as_str(),
                    None,
                    None,
                    Some(&head),
                ) {
                    Ok(true) => {}
                    Ok(false) => {
                        report_current_hold(db, &item, &mut out, &mut progress);
                        continue;
                    }
                    Err(error) => {
                        out.warnings.push(format!(
                            "PR #{}: could not reserve merge effect: {error}",
                            item.number
                        ));
                        continue;
                    }
                }
                step(PrqStatus::Merging.as_str(), "", &mut progress);

                // Prove authorship again on the re-read PR. This is a network
                // call, so it runs before the last local queue check, not
                // between that check and the merge.
                if let Err(reason) = crate::pr_authorship::revalidate_merge(
                    merge_proof.as_ref(),
                    forge,
                    &loc,
                    &fresh,
                ) {
                    hold_unmerged_ready(
                        db,
                        &item,
                        &blocker,
                        &head,
                        reason,
                        &mut out,
                        &mut progress,
                    );
                    continue;
                }

                // The callback may synchronously persist a new needs_human
                // hold. Re-read authorization after it returns and before the
                // forge mutation.
                if !queue_effect_authorized(db, &item) {
                    report_current_hold(db, &item, &mut out, &mut progress);
                    continue;
                }

                // Direct merge now, or ask the forge to merge itself once its
                // own rules allow (branch protection + required reviews stay
                // in charge) — the same op with `auto` flipped.
                let res = forge.merge_pr(
                    &loc,
                    PrRef::Number(item.number),
                    method,
                    cfg.delete_branch_on_merge,
                    Some(&head),
                    !direct,
                );
                let mut after_unavailable = None;
                let after = match forge.pr_status(&loc, PrRef::Number(item.number)) {
                    Ok(status) => match pr_queue::attest_pr_identity(
                        item.pr_url.as_deref(),
                        item.number,
                        &status.url,
                        status.number,
                    ) {
                        Ok(()) => Some(status),
                        Err(reason) => {
                            after_unavailable =
                                Some(format!("PR identity could not be re-attested: {reason}"));
                            tracing::warn!(target: "thegn::prq", "PR #{} merge re-read identity mismatch: {reason}", item.number);
                            None
                        }
                    },
                    Err(error) => {
                        after_unavailable =
                            Some(format!("could not re-read PR status: {}", describe(&error)));
                        tracing::debug!(target: "thegn::prq", %error, "could not re-read PR after merge request");
                        None
                    }
                };
                let outcome = match (after_unavailable, &res) {
                    (Some(reason), Ok(())) => {
                        thegn_core::pr_merge_outcome::MergeOutcome::Unknown(reason)
                    }
                    (_, result) => thegn_core::pr_merge_outcome::classify_merge(
                        direct,
                        result,
                        after.as_ref(),
                        Some(&head),
                    ),
                };
                match outcome {
                    thegn_core::pr_merge_outcome::MergeOutcome::Confirmed => {
                        let detail = "merged";
                        if let Err(error) = db.update_pr_status(
                            &item.key,
                            PrqStatus::Merged.as_str(),
                            Some(blocker.as_str()),
                            Some(detail),
                            Some(&head),
                        ) {
                            tracing::debug!(target: "thegn::prq", %error, "could not persist confirmed merge");
                        }
                        step(PrqStatus::Merged.as_str(), detail, &mut progress);
                        out.merged.push(item.number);
                    }
                    thegn_core::pr_merge_outcome::MergeOutcome::AutoMergeArmed => {
                        let detail = "auto-merge enabled — the forge will merge it";
                        if let Err(error) = db.update_pr_status(
                            &item.key,
                            PrqStatus::Ready.as_str(),
                            Some(blocker.as_str()),
                            Some(detail),
                            Some(&head),
                        ) {
                            tracing::debug!(target: "thegn::prq", %error, "could not persist armed auto-merge");
                        }
                        step(PrqStatus::Ready.as_str(), detail, &mut progress);
                        out.auto_merge_armed.push(item.number);
                    }
                    thegn_core::pr_merge_outcome::MergeOutcome::Queued => {
                        let detail =
                            "accepted into the forge merge queue; waiting for confirmation";
                        if let Err(error) = db.update_pr_status(
                            &item.key,
                            PrqStatus::Merging.as_str(),
                            Some(blocker.as_str()),
                            Some(detail),
                            Some(&head),
                        ) {
                            tracing::debug!(target: "thegn::prq", %error, "could not persist queued merge state");
                        }
                        step(PrqStatus::Merging.as_str(), detail, &mut progress);
                        out.queued.push(item.number);
                    }
                    thegn_core::pr_merge_outcome::MergeOutcome::Requested => {
                        let detail = "merge requested; waiting for the forge to confirm";
                        if let Err(error) = db.update_pr_status(
                            &item.key,
                            PrqStatus::Merging.as_str(),
                            Some(blocker.as_str()),
                            Some(detail),
                            Some(&head),
                        ) {
                            tracing::debug!(target: "thegn::prq", %error, "could not persist pending merge request");
                        }
                        step(PrqStatus::Merging.as_str(), detail, &mut progress);
                        out.merge_requested.push(item.number);
                    }
                    thegn_core::pr_merge_outcome::MergeOutcome::StaleHead { observed } => {
                        let old = head.chars().take(7).collect::<String>();
                        let new = observed.chars().take(7).collect::<String>();
                        let detail =
                            format!("head moved from {old} to {new} before the merge; refreshing");
                        if let Err(error) = db.update_pr_status(
                            &item.key,
                            PrqStatus::Watching.as_str(),
                            Some(blocker.as_str()),
                            Some(&detail),
                            Some(&head),
                        ) {
                            tracing::debug!(target: "thegn::prq", %error, "could not persist stale-head refresh");
                        }
                        step(PrqStatus::Watching.as_str(), &detail, &mut progress);
                        out.blocked.push(item.number);
                    }
                    thegn_core::pr_merge_outcome::MergeOutcome::Unknown(why) => {
                        let detail = format!("merge outcome unknown: {why}; re-checking next pass");
                        tracing::warn!(target: "thegn::prq", "PR #{}: {detail}", item.number);
                        if let Err(error) = db.update_pr_status(
                            &item.key,
                            PrqStatus::Merging.as_str(),
                            Some(blocker.as_str()),
                            Some(&detail),
                            Some(&head),
                        ) {
                            tracing::debug!(target: "thegn::prq", %error, "could not persist unknown merge outcome");
                        }
                        step(PrqStatus::Merging.as_str(), &detail, &mut progress);
                        out.merge_unknown.push(item.number);
                        out.warnings.push(format!("PR #{}: {detail}", item.number));
                    }
                    thegn_core::pr_merge_outcome::MergeOutcome::Closed => {
                        let detail = "closed on the forge without merging";
                        if let Err(error) = db.update_pr_status(
                            &item.key,
                            PrqStatus::Closed.as_str(),
                            Some(Blocker::Closed.as_str()),
                            Some(detail),
                            Some(&head),
                        ) {
                            tracing::debug!(target: "thegn::prq", %error, "could not persist closed PR");
                        }
                        step(PrqStatus::Closed.as_str(), detail, &mut progress);
                        out.dropped.push(item.number);
                    }
                    thegn_core::pr_merge_outcome::MergeOutcome::Rejected(why) => {
                        let detail = format!("merge refused: {why}");
                        if let Err(error) = db.update_pr_status(
                            &item.key,
                            PrqStatus::NeedsHuman.as_str(),
                            Some(blocker.as_str()),
                            Some(&detail),
                            Some(&head),
                        ) {
                            tracing::debug!(target: "thegn::prq", %error, "could not persist refused merge");
                        }
                        step(PrqStatus::NeedsHuman.as_str(), &detail, &mut progress);
                        out.needs_human.push(item.number);
                    }
                }
            }

            QueueAction::NeedsHuman(reason) => {
                // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                let _ = db.update_pr_status(
                    &item.key,
                    PrqStatus::NeedsHuman.as_str(),
                    Some(blocker.as_str()),
                    Some(&reason),
                    Some(&head),
                );
                step(PrqStatus::NeedsHuman.as_str(), &reason, &mut progress);
                out.needs_human.push(item.number);
            }

            QueueAction::DispatchAgent(kind) => {
                if let Some(reason) = crate::agent_run::headless_unsupported() {
                    let code = crate::agent_run::headless_capability()
                        .task_kinds
                        .into_iter()
                        .find(|capability| capability.kind == kind)
                        .and_then(|capability| capability.reason_code);
                    let detail = reason.clone();
                    let status = PrqStatus::for_blocker(&blocker);
                    if let Err(error) = db.update_pr_status(
                        &item.key,
                        status.as_str(),
                        Some(blocker.as_str()),
                        Some(&detail),
                        Some(&head),
                    ) {
                        tracing::debug!(%error, "could not persist unsupported-platform PR hold");
                    }
                    if let Some(code) = code {
                        record_admission_refusal(
                            db,
                            &item,
                            &head,
                            &AgentAdmissionRefusal::UnsupportedHeadlessPlatform { kind },
                        );
                        out.warnings.push(format!(
                            "PR #{} held [{}]: {reason}",
                            item.number,
                            code.as_str()
                        ));
                        out.unsupported_headless_platform.push(item.number);
                    }
                    out.blocked.push(item.number);
                    step(status.as_str(), &detail, &mut progress);
                    continue;
                }
                let authorship = match crate::pr_authorship::acquire(
                    cfg.own_prs_only,
                    db,
                    forge,
                    &loc,
                    &item.forge,
                    item.number,
                    &fetched.pr,
                ) {
                    Ok(proof) => proof,
                    Err(reason) => {
                        out.warnings.push(format!("PR #{}: {reason}", item.number));
                        out.needs_human.push(item.number);
                        step(PrqStatus::NeedsHuman.as_str(), reason, &mut progress);
                        continue;
                    }
                };
                // Before waking an agent on a red build, try the cheap thing: a
                // lot of red CI is a flake, and a re-run costs nothing but a
                // little wall-clock.
                if kind == TaskKind::PrCiFailure && attempts == 0 {
                    if let Err(refusal) = reattest(db, forge, &loc, &item, &fetched) {
                        let (status, detail, needs_human) =
                            reattest_hold(db, &item, &refusal, "CI rerun");
                        out.warnings.push(format!("PR #{}: {detail}", item.number));
                        if needs_human {
                            out.needs_human.push(item.number);
                        } else {
                            out.blocked.push(item.number);
                        }
                        step(status.as_str(), &detail, &mut progress);
                        continue;
                    }
                    // Spend the durable per-head allowance before the network
                    // mutation. An error may mean the provider accepted the
                    // request but its response was lost; keep it spent and
                    // let this pass continue to remediation.
                    match db.reserve_pr_ci_rerun(
                        &item.key,
                        item.last_head_oid.as_deref(),
                        &head,
                    ) {
                        Ok(true) => match forge.rerun_failed(&loc, PrRef::Number(item.number)) {
                            Ok(n) if n > 0 => {
                                let detail = format!("re-ran {n} failed check(s) before dispatching");
                                // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                                let _ = db.update_pr_status(
                                    &item.key,
                                    PrqStatus::BlockedCi.as_str(),
                                    Some(blocker.as_str()),
                                    Some(&detail),
                                    Some(&head),
                                );
                                step(PrqStatus::BlockedCi.as_str(), &detail, &mut progress);
                                out.blocked.push(item.number);
                                continue;
                            }
                            Ok(_) => {}
                            Err(error) => out.warnings.push(format!(
                                "PR #{}: CI rerun response was ambiguous; retry allowance remains spent: {}",
                                item.number,
                                describe(&error)
                            )),
                        },
                        Ok(false) => {
                            if !queue_effect_authorized(db, &item) {
                                report_current_hold(db, &item, &mut out, &mut progress);
                                continue;
                            }
                        }
                        Err(error) => out.warnings.push(format!(
                            "PR #{}: could not reserve CI rerun; continuing without rerun: {error}",
                            item.number
                        )),
                    }
                }

                // Enforce the in-force isolation floor before the handoff.
                // Gate BEFORE consuming an attempt: a fail-closed miss, or an
                // unbuildable sandbox under a demanded floor, is an INFRASTRUCTURE
                // failure — hold the PR and NEVER mark it needs_human.
                let dispatch = crate::agent_run::agent_floor_gate(
                    full,
                    item.worktree.as_deref().unwrap_or_default(),
                    cfg.agent_sandbox,
                    cfg.agent_isolation_floor,
                    cfg.agent_on_floor_miss,
                );
                let (sandbox, isolation) = match dispatch {
                    crate::agent_run::AgentDispatch::InfraHold(reason) => (
                        None,
                        thegn_core::pr_queue::IsolationAdmission::Refused(reason),
                    ),
                    crate::agent_run::AgentDispatch::RunDegraded(spec, warning) => {
                        thegn_core::msg::warn(&warning);
                        (
                            Some(spec),
                            thegn_core::pr_queue::IsolationAdmission::Degraded(warning),
                        )
                    }
                    crate::agent_run::AgentDispatch::Run(spec) => (
                        Some(spec),
                        thegn_core::pr_queue::IsolationAdmission::Admitted,
                    ),
                };
                if let Err(refusal) =
                    thegn_core::pr_queue::admit_prepared_dispatch(kind, true, &isolation)
                {
                    let reason = refusal.to_string();
                    // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                    let _ = db.update_pr_status(
                        &item.key,
                        PrqStatus::BlockedCi.as_str(),
                        Some(blocker.as_str()),
                        Some(&reason),
                        Some(&head),
                    );
                    // After the status write the row carries `head` (a CI rerun
                    // reservation may already have moved it), so the fence matches.
                    record_admission_refusal(db, &item, &head, &refusal);
                    step(PrqStatus::BlockedCi.as_str(), &reason, &mut progress);
                    out.blocked.push(item.number);
                    continue;
                }
                let sandbox = sandbox.expect("admitted isolation carries a sandbox spec");

                let (Some(wt), Some(template)) = (item.worktree.as_deref(), agent_cmd.as_deref())
                else {
                    continue;
                };
                let ci_log = if kind == TaskKind::PrCiFailure {
                    let current_context = thegn_svc::ci::cache_context(
                        &GitLoc::for_worktree(Path::new(wt)),
                        &full.repo_ci(repo_root),
                    );
                    pr_ci_log_evidence(db, wt, &head, current_context.as_deref())
                } else {
                    None
                };
                let prepared =
                    compose_with_log(cfg, kind, wt, &item, &fetched, &blocker, ci_log.as_deref());
                if let Err(refusal) = thegn_core::pr_queue::admit_prepared_dispatch(
                    kind,
                    prepared.is_some(),
                    &thegn_core::pr_queue::IsolationAdmission::Admitted,
                ) {
                    let reason = refusal.to_string();
                    if let Err(error) = db.update_pr_status(
                        &item.key,
                        PrqStatus::for_blocker(&blocker).as_str(),
                        Some(blocker.as_str()),
                        Some(&reason),
                        Some(&head),
                    ) {
                        tracing::debug!(%error, "could not persist invalid PR prompt refusal");
                    }
                    record_admission_refusal(db, &item, &head, &refusal);
                    out.warnings.push(format!("PR #{}: {reason}", item.number));
                    out.blocked.push(item.number);
                    step(
                        PrqStatus::for_blocker(&blocker).as_str(),
                        &reason,
                        &mut progress,
                    );
                    continue;
                }
                let (vars, prompt) =
                    prepared.expect("prepared dispatch admitted only with a prompt");
                // Preparation can block. Recheck author/account/head before
                // consuming the attempt; unknown or changed evidence holds.
                if let Err(reason) = crate::pr_authorship::revalidate(
                    authorship.as_ref(),
                    db,
                    forge,
                    &loc,
                    &fetched.pr,
                    false,
                ) {
                    out.warnings.push(format!("PR #{}: {reason}", item.number));
                    // Revalidation is a diagnostic for this pass, not a
                    // durable settled transition. Preserve the existing row
                    // status so the panel and inbox agree with the DB.
                    step(&current_status(db, &item.key), reason, &mut progress);
                    continue;
                }
                let actual_branch = read_checkout(
                    &GitLoc::from_db(wt, None),
                    &["rev-parse", "--abbrev-ref", "HEAD"],
                );
                let branch_text = match &actual_branch {
                    CheckoutRead::Value(branch) => Some(branch.as_str()),
                    CheckoutRead::Missing | CheckoutRead::Unreadable(_) => None,
                };
                if !checkout_matches(branch_text, &fetched.pr.head_ref_name) {
                    let actual = branch_hold_actual(&actual_branch);
                    let reason = format!(
                        "worktree {wt} is on branch {actual}, but PR #{} head is {}; agent dispatch held",
                        item.number, fetched.pr.head_ref_name
                    );
                    if let Err(error) = db.update_pr_status(
                        &item.key,
                        PrqStatus::NeedsHuman.as_str(),
                        None,
                        Some(&reason),
                        Some(&head),
                    ) {
                        tracing::debug!(target: "thegn::prq", %error, "could not persist checkout branch hold");
                    }
                    tracing::warn!(target: "thegn::prq", "PR #{}: {reason}", item.number);
                    out.warnings.push(format!("PR #{}: {reason}", item.number));
                    out.needs_human.push(item.number);
                    step(PrqStatus::NeedsHuman.as_str(), &reason, &mut progress);
                    continue;
                }
                if let Err(refusal) = reattest(db, forge, &loc, &item, &fetched) {
                    let (status, detail, needs_human) =
                        reattest_hold(db, &item, &refusal, "agent dispatch");
                    out.warnings.push(format!("PR #{}: {detail}", item.number));
                    if needs_human {
                        out.needs_human.push(item.number);
                    } else {
                        out.blocked.push(item.number);
                    }
                    step(status.as_str(), &detail, &mut progress);
                    continue;
                }
                let next = attempts + 1;
                let note = format!("agent fixing ({next}/{})", cfg.agent_max_attempts);
                let owner = crate::pr_agent_lease::owner_hint();
                let request = pr_queue::PrAgentAdmit {
                    key: &item.key,
                    expected_attempts: attempts,
                    expected_checkout_gen: item.checkout_gen,
                    max_attempts: cfg.agent_max_attempts,
                    head: &head,
                    blocker: blocker.as_str(),
                    detail: &note,
                    lease_until_ms: crate::pr_agent_lease::lease_until_ms(),
                    owner_hint: Some(&owner),
                    ci_candidate: None,
                };
                let guard = match crate::pr_agent_lease::PrAgentGuard::admit(db, &request) {
                    Ok(Ok(guard)) => guard,
                    Ok(Err(refusal)) => {
                        let text = format!("PR #{}: agent not dispatched: {refusal}", item.number);
                        out.warnings.push(text.clone());
                        out.blocked.push(item.number);
                        step(&current_status(db, &item.key), &text, &mut progress);
                        continue;
                    }
                    Err(error) => {
                        let text = format!(
                            "PR #{}: could not record the agent dispatch ({error}); agent not started",
                            item.number
                        );
                        out.warnings.push(text.clone());
                        out.blocked.push(item.number);
                        step(&current_status(db, &item.key), &text, &mut progress);
                        continue;
                    }
                };
                step(PrqStatus::AgentRunning.as_str(), &note, &mut progress);

                let verdict = crate::agent_run::run_outcome_cancellable(
                    &crate::agent_run::AgentTaskRun {
                        kind,
                        worktree: wt,
                        prompt: &prompt,
                        command_template: template,
                        vars: &vars,
                        timeout_secs: cfg.agent_timeout_secs,
                        sandbox,
                        credential_free: true,
                    },
                    guard.cancel_flag(),
                );
                if let Some(reason) = verdict.not_started() {
                    match guard.finish_not_started(db, reason) {
                        crate::pr_agent_lease::NotStartedRelease::Refunded => {
                            let detail = crate::pr_agent_lease::not_started_detail(reason, false);
                            let warning = format!("PR #{}: {detail}", item.number);
                            tracing::warn!(target: "thegn::prq", pr = item.number, "{warning}");
                            out.warnings.push(warning);
                            step(PrqStatus::NeedsHuman.as_str(), &detail, &mut progress);
                            out.needs_human.push(item.number);
                        }
                        crate::pr_agent_lease::NotStartedRelease::RefundFailed(error) => {
                            let detail = crate::pr_agent_lease::not_started_detail(reason, true);
                            let warning = format!("PR #{}: {detail} ({error})", item.number);
                            tracing::warn!(target: "thegn::prq", pr = item.number, %error, "{warning}");
                            out.warnings.push(warning);
                            step(PrqStatus::NeedsHuman.as_str(), &detail, &mut progress);
                            out.needs_human.push(item.number);
                        }
                        crate::pr_agent_lease::NotStartedRelease::LeaseLost => {
                            out.warnings.push(format!("PR #{}: agent lease could not be confirmed while the agent ran; the next refresh re-evaluates the row", item.number));
                        }
                    }
                    continue;
                }

                let fresh = authorship.as_ref().and_then(|_| {
                    forge
                        .pr_status(&loc, PrRef::Number(item.number))
                        .ok()
                        .filter(|pr| {
                            pr_queue::attest_pr_identity(
                                item.pr_url.as_deref(),
                                item.number,
                                &pr.url,
                                pr.number,
                            )
                            .is_ok()
                        })
                });
                let remote_after: Option<String> = if authorship.is_some() {
                    fresh.as_ref().map(|pr| pr.head_ref_oid.clone())
                } else {
                    forge
                        .pr_status(&loc, PrRef::Number(item.number))
                        .ok()
                        .filter(|pr| {
                            pr_queue::attest_pr_identity(
                                item.pr_url.as_deref(),
                                item.number,
                                &pr.url,
                                pr.number,
                            )
                            .is_ok()
                        })
                        .map(|pr| pr.head_ref_oid)
                };
                let own =
                    crate::pr_agent_lease::observe_own_head(&loc, &head, || remote_after.clone());
                let head_outcome = crate::pr_head_outcome::observe_outcome(
                    &loc,
                    &head,
                    remote_after.as_deref(),
                    !guard.lease_lost(),
                );
                let head_warning = head_outcome.and_then(|outcome| {
                    crate::pr_head_outcome::outcome_warning(item.number, outcome, cfg)
                });
                match crate::pr_authorship::revalidate_after_agent(
                    authorship.as_ref(),
                    db,
                    forge,
                    &loc,
                    fresh.as_ref(),
                    own.as_deref(),
                ) {
                    Ok(()) => {
                        if let Some(own) = own
                            && let Some(warning) = crate::pr_agent_lease::own_head_record_warning(
                                item.number,
                                guard.record_own_head(db, &head, &own),
                            )
                        {
                            out.warnings.push(warning);
                        }
                        if let Some(outcome) = head_outcome
                            && let Some(warning) = crate::pr_agent_lease::outcome_record_warning(
                                item.number,
                                guard.record_outcome(db, outcome),
                            )
                        {
                            out.warnings.push(warning);
                        }
                        if let Some(warning) = head_warning {
                            out.warnings.push(warning);
                        }
                        match guard.finish(db, None) {
                            Ok(true) => {}
                            Ok(false) => out.warnings.push(format!("PR #{}: agent lease could not be confirmed while the agent ran; the next refresh re-evaluates the row", item.number)),
                            Err(error) => out.warnings.push(format!("PR #{}: agent lease could not be confirmed while the agent ran; the next refresh re-evaluates the row ({error})", item.number)),
                        }
                    }
                    Err(reason) => {
                        match guard.finish(
                            db,
                            Some((PrqStatus::NeedsHuman.as_str(), reason)),
                        ) {
                            Ok(true) => {}
                            Ok(false) => out.warnings.push(format!("PR #{}: agent lease could not be confirmed while the agent ran; the next refresh re-evaluates the row", item.number)),
                            Err(error) => out.warnings.push(format!("PR #{}: agent lease could not be confirmed while the agent ran; the next refresh re-evaluates the row ({error})", item.number)),
                        }
                        step(PrqStatus::NeedsHuman.as_str(), reason, &mut progress);
                        out.warnings.push(format!("PR #{}: {reason}", item.number));
                        out.needs_human.push(item.number);
                    }
                }

                // The exit code decides nothing — the next refresh does, exactly
                // as in the merge queue. An agent can exit non-zero having pushed
                // a good fix, or exit zero having done nothing.
            }
        }
    }
    out
}

fn checkout_matches(actual: Option<&str>, expected: &str) -> bool {
    actual.is_some_and(|branch| branch == expected)
}

/// What a checkout identity read established. `Missing` is Git (or the OS) answering "no such
/// worktree"; `Unreadable` is Git not being askable or not answering (spawn failure, timeout,
/// output limit, invalid UTF-8, an unreachable ssh host, empty success): the caller must not
/// claim the checkout is gone.
#[derive(Debug, PartialEq, Eq)]
enum CheckoutRead {
    Value(String),
    Missing,
    Unreadable(String),
}

/// Pure classification of one `GitLoc::git_text` result. `remote` is true for every loc but
/// `GitLoc::Local` (exit status 255 is ssh's own connection failure there, not Git's answer).
fn classify_checkout_read(
    result: Result<String, thegn_core::git_run::GitTextError>,
    remote: bool,
) -> CheckoutRead {
    use thegn_core::git_run::{GitOutcome, GitTextError};
    match result {
        Ok(text) if !text.is_empty() => CheckoutRead::Value(text),
        Ok(_) => CheckoutRead::Unreadable("Git printed nothing".to_owned()),
        Err(GitTextError::Failed(GitOutcome::Exit {
            code: Some(255),
            stderr_tail,
        })) => {
            if remote {
                CheckoutRead::Unreadable(one_line(&stderr_tail))
            } else {
                CheckoutRead::Missing
            }
        }
        Err(GitTextError::Failed(GitOutcome::Exit { .. })) => CheckoutRead::Missing,
        Err(GitTextError::Failed(GitOutcome::Spawn(error))) => {
            CheckoutRead::Unreadable(one_line(&error.to_string()))
        }
        Err(error) => CheckoutRead::Unreadable(one_line(&error.to_string())),
    }
}

/// One line, at most 200 characters (a Git stderr tail can be long and multi-line; this text lands
/// in a status reason and a warning).
fn one_line(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

fn read_checkout(loc: &GitLoc, args: &[&str]) -> CheckoutRead {
    classify_checkout_read(loc.git_text(args), !matches!(loc, GitLoc::Local(_)))
}

/// The branch text of an agent-dispatch hold reason.
fn branch_hold_actual(read: &CheckoutRead) -> String {
    match read {
        CheckoutRead::Value(branch) => branch.clone(),
        CheckoutRead::Missing => "unknown".to_owned(),
        CheckoutRead::Unreadable(why) => format!("unknown (could not be read: {why})"),
    }
}

/// Re-read both durable queue authorization and forge identity immediately
/// before a mutation. A stale read cannot authorize an effect after a rebind.
pub(crate) fn reattest(
    db: &Db,
    forge: &dyn Forge,
    loc: &GitLoc,
    item: &PrItem,
    expected: &FetchedPr,
) -> Result<thegn_core::forge::model::PrStatus, ReattestRefusal> {
    let fresh = forge
        .pr_status(loc, PrRef::Number(item.number))
        .map_err(|error| format!("could not re-attest PR before effect: {}", describe(&error)))?;
    pr_queue::attest_pr_identity(
        item.pr_url.as_deref(),
        item.number,
        &fresh.url,
        fresh.number,
    )?;
    let snapshot = queue_snapshot(item);
    let current = db
        .list_pr_queue()
        .map_err(|error| {
            ReattestRefusal::Other(format!("could not re-read PR queue row: {error}"))
        })?
        .into_iter()
        .find(|row| row.key == item.key);
    if let Some(row) = current.as_ref()
        && let Some(status) = PrqStatus::parse(&row.status)
        && status.is_settled()
    {
        return Err(held_refusal(row));
    }
    pr_queue::attest_queue_row(&snapshot, current.as_ref())?;
    if fresh.head_ref_oid != expected.pr.head_ref_oid
        || fresh.head_ref_name != expected.pr.head_ref_name
    {
        return Err(ReattestRefusal::HeadMoved);
    }
    if let Some(worktree) = item.worktree.as_deref() {
        let hint = format!("run `thegn pr queue rebind --pr {}`", item.number);
        let actual_root = match read_checkout(loc, &["rev-parse", "--show-toplevel"]) {
            CheckoutRead::Value(root) => root,
            CheckoutRead::Missing => {
                return Err(ReattestRefusal::Other(format!(
                    "queued checkout is missing or no longer a Git worktree; {hint}"
                )));
            }
            CheckoutRead::Unreadable(why) => {
                return Err(ReattestRefusal::Other(format!(
                    "queued checkout could not be read ({why}); {hint}"
                )));
            }
        };
        if !checkout_root_matches(loc, &actual_root, worktree).ok_or_else(|| {
            ReattestRefusal::Other(format!(
                "queued checkout identity could not be verified; {hint}"
            ))
        })? {
            return Err(ReattestRefusal::Other(format!(
                "queued checkout now resolves to another repository; {hint}"
            )));
        }
        let branch = match read_checkout(loc, &["rev-parse", "--abbrev-ref", "HEAD"]) {
            CheckoutRead::Value(branch) => branch,
            CheckoutRead::Missing => {
                return Err(ReattestRefusal::Other(format!(
                    "queued checkout branch could not be verified; {hint}"
                )));
            }
            CheckoutRead::Unreadable(why) => {
                return Err(ReattestRefusal::Other(format!(
                    "queued checkout branch could not be read ({why}); {hint}"
                )));
            }
        };
        if !checkout_matches(Some(&branch), &expected.pr.head_ref_name) {
            return Err(ReattestRefusal::Other(format!(
                "queued checkout branch changed; {hint}"
            )));
        }
    }
    let current = db
        .list_pr_queue()
        .map_err(|error| {
            ReattestRefusal::Other(format!("could not re-read PR queue row: {error}"))
        })?
        .into_iter()
        .find(|row| row.key == item.key);
    if let Some(row) = current.as_ref()
        && let Some(status) = PrqStatus::parse(&row.status)
        && status.is_settled()
    {
        return Err(held_refusal(row));
    }
    pr_queue::attest_queue_row(&snapshot, current.as_ref())?;
    let lease = db.pr_agent_lease_view(&item.key).map_err(|error| {
        ReattestRefusal::Other(format!("could not re-read the PR-agent lease: {error}"))
    })?;
    if let Some(view) = lease.as_ref()
        && pr_queue::pr_agent_lease_live(Some(view), thegn_core::util::now_ms())
    {
        return Err(ReattestRefusal::LeaseLive {
            generation: view.generation,
        });
    }
    Ok(fresh)
}

/// Why `reattest` refused an effect. Callers branch on the variant, never on
/// the wording: a moved head is a refresh, a live lease belongs to the running
/// agent, and everything else needs a human.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReattestRefusal {
    /// The forge head or head branch changed since this pass fetched the PR.
    HeadMoved,
    /// A PR agent admitted after this pass started holds the row's lease.
    LeaseLive { generation: i64 },
    /// The queue row settled mid-pass (a hold, a merge, a close): its status
    /// belongs to whoever settled it, so the effect stops and nothing is written.
    Held {
        status: String,
        detail: Option<String>,
    },
    /// Identity, checkout or queue-row attestation failed.
    Other(String),
}

impl ReattestRefusal {
    /// The human detail for this refusal, naming the blocked effect.
    pub(crate) fn detail(&self, effect: &str) -> String {
        match self {
            Self::HeadMoved => format!("head moved before {effect}; refreshing"),
            Self::LeaseLive { generation } => format!(
                "a PR agent is running (lease generation {generation}); not applying the {effect}"
            ),
            Self::Held { status, detail } => match detail.as_deref() {
                Some(detail) => {
                    format!("PR queue row is `{status}`: {detail}; not applying the {effect}")
                }
                None => format!("PR queue row is `{status}`; not applying the {effect}"),
            },
            Self::Other(reason) => reason.replace("before effect", &format!("before {effect}")),
        }
    }
}

impl From<String> for ReattestRefusal {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

fn checkout_root_matches(loc: &GitLoc, actual_root: &str, worktree: &str) -> Option<bool> {
    if matches!(loc, GitLoc::Local(_)) {
        // The stored binding can be a subdirectory; resolve both paths through Git.
        let expected_root = match read_checkout(
            &GitLoc::from_db(worktree, None),
            &["rev-parse", "--show-toplevel"],
        ) {
            CheckoutRead::Value(root) => root,
            CheckoutRead::Missing | CheckoutRead::Unreadable(_) => return None,
        };
        return Some(
            Path::new(actual_root.trim()).canonicalize().ok()?
                == Path::new(expected_root.trim()).canonicalize().ok()?,
        );
    }
    // Remote/provider paths belong to their Git location, not the host filesystem.
    Some(actual_root.trim() == worktree)
}

/// Map a pre-effect `reattest` refusal to the row's hold. A moved head goes
/// back to watching; a live lease is the running agent's row, so nothing is
/// written and the step reports `agent_running`; anything else needs a human.
/// Returns the status to step, the detail, and whether the row needs a human.
fn reattest_hold(
    db: &Db,
    item: &PrItem,
    refusal: &ReattestRefusal,
    effect: &str,
) -> (PrqStatus, String, bool) {
    let detail = refusal.detail(effect);
    let (status, needs_human) = match refusal {
        ReattestRefusal::HeadMoved => (PrqStatus::Watching, false),
        ReattestRefusal::LeaseLive { .. } => (PrqStatus::AgentRunning, false),
        // The settler's status is reported as-is: a `needs_human` hold is
        // counted as needing a human, like `report_current_hold` does.
        ReattestRefusal::Held { status, .. } => {
            let held = PrqStatus::parse(status).unwrap_or(PrqStatus::NeedsHuman);
            (held, held == PrqStatus::NeedsHuman)
        }
        ReattestRefusal::Other(_) => (PrqStatus::NeedsHuman, true),
    };
    // A live lease is the running agent's row and a settled row is whoever
    // settled it: neither is overwritten. Any other hold is written only while
    // the row is still unsettled (THE-3524).
    if !matches!(
        refusal,
        ReattestRefusal::LeaseLive { .. } | ReattestRefusal::Held { .. }
    ) && let Err(error) =
        db.update_pr_status_if_unsettled(&item.key, status.as_str(), None, Some(&detail), None)
    {
        tracing::debug!(target: "thegn::prq", %error, effect, "could not persist pre-effect attestation hold");
    }
    (status, detail, needs_human)
}

fn queue_snapshot(item: &PrItem) -> QueueRowSnapshot {
    QueueRowSnapshot {
        number: item.number,
        key: item.key.clone(),
        pr_url: item.pr_url.clone(),
        forge: item.forge.clone(),
        worktree: item.worktree.clone(),
        branch: item.branch.clone(),
        checkout_gen: item.checkout_gen,
        status: item.status.clone(),
    }
}

fn held_refusal(row: &PrQueueRow) -> ReattestRefusal {
    ReattestRefusal::Held {
        status: row.status.clone(),
        detail: row.detail.clone(),
    }
}

fn queue_effect_authorized(db: &Db, item: &PrItem) -> bool {
    let Ok(rows) = db.list_pr_queue() else {
        return false;
    };
    let current = rows.into_iter().find(|row| row.key == item.key);
    pr_queue::attest_queue_row(&queue_snapshot(item), current.as_ref()).is_ok()
}

/// Leave a green PR thegn may not merge as `ready` for its author. This also
/// releases a row already reserved as `merging`; a hold another writer
/// persisted in the meantime wins and is reported instead.
fn hold_unmerged_ready(
    db: &Db,
    item: &PrItem,
    blocker: &Blocker,
    head: &str,
    reason: &str,
    out: &mut PrOutcome,
    progress: &mut dyn FnMut(&PrStep),
) {
    match db.update_pr_status_if_unsettled(
        &item.key,
        PrqStatus::Ready.as_str(),
        Some(blocker.as_str()),
        Some(reason),
        Some(head),
    ) {
        Ok(true) => {}
        Ok(false) => {
            report_current_hold(db, item, out, progress);
            return;
        }
        Err(error) => {
            tracing::debug!(target: "thegn::prq", %error, "could not persist own-PR merge hold");
        }
    }
    out.warnings.push(format!("PR #{}: {reason}", item.number));
    out.ready.push(item.number);
    progress(&PrStep {
        key: &item.key,
        number: item.number,
        branch: &item.branch,
        status: PrqStatus::Ready.as_str(),
        detail: reason,
    });
}

fn report_current_hold(
    db: &Db,
    item: &PrItem,
    out: &mut PrOutcome,
    progress: &mut dyn FnMut(&PrStep),
) {
    let row = db
        .list_pr_queue()
        .ok()
        .and_then(|rows| rows.into_iter().find(|row| row.key == item.key));
    let (status, detail) = match row.as_ref() {
        Some(row) => (row.status.as_str(), row.detail.as_deref().unwrap_or("")),
        None => (
            PrqStatus::NeedsHuman.as_str(),
            "PR queue authorization changed",
        ),
    };
    let detail = if detail.is_empty() {
        "PR queue authorization changed".to_owned()
    } else {
        detail.to_owned()
    };
    out.warnings.push(format!("PR #{}: {detail}", item.number));
    if PrqStatus::parse(status).is_some_and(PrqStatus::is_settled) {
        if status == PrqStatus::NeedsHuman.as_str() {
            out.needs_human.push(item.number);
        } else {
            out.dropped.push(item.number);
        }
    } else {
        out.blocked.push(item.number);
    }
    progress(&PrStep {
        key: &item.key,
        number: item.number,
        branch: &item.branch,
        status,
        detail: &detail,
    });
}

/// Reconcile the complete THE-27 review snapshot for one explicitly watched
/// queue row. Every call is made by the existing blocking queue worker.
/// Transient provider failures return `Stale` without touching roster rows.
fn refresh_review_tasks(
    cfg: &PrQueueConfig,
    forge: &dyn Forge,
    repo_root: &Path,
    db: &Db,
    item: &PrItem,
    fetched: &FetchedPr,
    out: &mut PrOutcome,
) -> ReviewRefresh {
    if !cfg.watches(PrWatchKind::Review) {
        return ReviewRefresh::NotWatched;
    }

    let Some((owner, repo)) = owner_repo_from_url(&fetched.pr.url) else {
        out.warnings.push(format!(
            "PR #{}: review refresh could not identify the repository",
            item.number
        ));
        return ReviewRefresh::Stale;
    };
    let repository = format!("{owner}/{repo}");
    let repo_ref = RepoRef { owner, repo };
    // The repo root is only a read-only forge/cache location for by-number
    // rows. It is never an executable identity and must not enter the task.
    // Never fall back to an empty location: that would query the forge from
    // the process cwd, which can belong to another repository's PR #N.
    let Some(query_worktree) = item.worktree.as_deref().or_else(|| repo_root.to_str()) else {
        out.warnings.push(format!(
            "PR #{} review is stale: the repository root is not valid UTF-8 and the row has no worktree",
            item.number
        ));
        return ReviewRefresh::Stale;
    };
    let execution_worktree = item.worktree.as_deref().unwrap_or_default();
    let loc = GitLoc::from_db(query_worktree, None);
    let conversation = match forge.conversation(&loc, &repo_ref, item.number) {
        Ok(conversation) => conversation,
        Err(error) => {
            out.warnings.push(format!(
                "PR #{} review is stale: {}",
                item.number,
                error.describe()
            ));
            return ReviewRefresh::Stale;
        }
    };
    let diff = match forge.pr_diff(&loc, PrRef::Number(item.number)) {
        Ok(diff) => diff,
        Err(error) => {
            out.warnings.push(format!(
                "PR #{} review is stale: {}",
                item.number,
                error.describe()
            ));
            return ReviewRefresh::Stale;
        }
    };
    let snapshot = thegn_core::review::PrReviewSnapshot {
        worktree_key: execution_worktree.to_string(),
        branch: item.branch.clone(),
        pr_number: item.number,
        head_oid: fetched.pr.head_ref_oid.clone(),
        fetched_at: thegn_core::util::now(),
        conversation,
        diff,
    };
    // Complete payload only. This is the same cache consumed by THE-27's
    // panel/diff projection; a DB miss merely makes the next hydrate stale.
    if !execution_worktree.is_empty()
        && let Err(error) = db.put_pr_review_cache(&snapshot)
    {
        tracing::warn!(target: "thegn::prq", %error, number = item.number, "review cache write failed");
    }

    let existing_rows = match db.list_review_tasks() {
        Ok(rows) => rows,
        Err(error) => {
            out.warnings.push(format!(
                "PR #{} review roster is unavailable: {error}",
                item.number
            ));
            return ReviewRefresh::Stale;
        }
    };
    let existing: Vec<ExistingReviewTask> =
        existing_rows.iter().map(ExistingReviewTask::from).collect();
    let context = PrReviewTaskContext {
        forge: item.forge.as_str(),
        repository: repository.as_str(),
        pr_url: fetched.pr.url.as_str(),
        pr_title: fetched.pr.title.as_str(),
        base: fetched.pr.base_ref_name.as_str(),
        worktree_path: execution_worktree,
        role: cfg.agent.as_str(),
        prompt_template: cfg.prompts.resolve(TaskKind::PrReview),
    };
    let plan = match reconcile_review_tasks(&snapshot, context, &existing) {
        Ok(plan) => plan,
        Err(error) => {
            out.warnings.push(format!(
                "PR #{} review task template is invalid: {error}",
                item.number
            ));
            return ReviewRefresh::Stale;
        }
    };

    for resolution in plan.resolutions {
        match db.resolve_review_task(&resolution) {
            Ok(true) => {
                if let Err(error) = db.put_review_thread_resolved_notification(&resolution) {
                    tracing::warn!(target: "thegn::prq", %error, task = resolution.dispatch_id, "review resolution notification failed");
                }
            }
            Ok(false) => {}
            Err(error) => out.warnings.push(format!(
                "PR #{} review resolution could not be persisted: {error}",
                item.number
            )),
        }
    }
    let mut missed_pending_clear = false;
    for clear in plan.pending_clears {
        match db.clear_review_task_pending(&clear) {
            Ok(true) => {}
            Ok(false) => missed_pending_clear = true,
            Err(error) => out.warnings.push(format!(
                "PR #{} stale review revision could not be cleared: {error}",
                item.number
            )),
        }
    }
    let mut upserts = plan.upserts;
    if missed_pending_clear {
        // The handoff may have promoted the stale pending snapshot just before
        // our conditional clear. Reconcile once against the now-current roster
        // so that revision is replaced by the snapshot in this refresh.
        match db.list_review_tasks() {
            Ok(rows) => {
                let current: Vec<ExistingReviewTask> =
                    rows.iter().map(ExistingReviewTask::from).collect();
                match reconcile_review_tasks(&snapshot, context, &current) {
                    Ok(retry) => upserts.extend(retry.upserts),
                    Err(error) => out.warnings.push(format!(
                        "PR #{} stale review revision could not be reconciled: {error}",
                        item.number
                    )),
                }
            }
            Err(error) => out.warnings.push(format!(
                "PR #{} stale review revision could not be rechecked: {error}",
                item.number
            )),
        }
    }
    for upsert in upserts {
        let revised = upsert.existing_id.is_some();
        match db.upsert_review_task_with_change(&upsert) {
            Ok((_, true)) => {
                if let Err(error) = db.put_review_task_queued_notification(&upsert.event, revised) {
                    tracing::warn!(target: "thegn::prq", %error, source = %upsert.source_key, "review task notification failed");
                }
                tracing::info!(
                    target: "thegn::prq",
                    event = upsert.event.event,
                    source_key = %upsert.event.source_key,
                    source_revision = %upsert.event.source_revision,
                    "review task event"
                );
                out.review_events.push((upsert.event, revised));
            }
            Ok((_, false)) => {}
            Err(error) => out.warnings.push(format!(
                "PR #{} review task could not be persisted: {error}",
                item.number
            )),
        }
    }

    let issue_id = thegn_core::pr_review_tasks::review_issue_id(&context, item.number);
    let has_task = db.list_review_tasks().is_ok_and(|rows| {
        rows.into_iter()
            .any(|row| row.issue_id == issue_id && row.status != AgentDispatchStatus::Done)
    });
    let actionable = snapshot
        .conversation
        .threads
        .iter()
        .any(|thread| !thread.resolved && !thread.id.trim().is_empty())
        || (snapshot.conversation.threads.is_empty()
            && (snapshot.conversation.reviews_truncated && has_task
                || thegn_core::pr_review_tasks::requested_change_review(&snapshot).is_some()));
    ReviewRefresh::Reconciled {
        actionable,
        has_task,
    }
}

/// Per-thread reconciliation owns watched review work. The aggregate queue
/// classifier remains visible, but it must never start a competing PR-wide
/// `PrReview` run. A provider that supplies no actionable body/thread is
/// explicitly parked for a human instead of receiving an empty prompt.
fn suppress_aggregate_review_dispatch(
    action: QueueAction,
    blocker: &Blocker,
    refresh: ReviewRefresh,
) -> QueueAction {
    if !matches!(blocker, Blocker::ChangesRequested)
        || !matches!(action, QueueAction::DispatchAgent(TaskKind::PrReview))
    {
        return action;
    }
    match refresh {
        ReviewRefresh::Reconciled {
            actionable: false, ..
        } => QueueAction::NeedsHuman(
            "changes requested, but the forge supplied no actionable review thread or body".into(),
        ),
        ReviewRefresh::Reconciled {
            actionable: true,
            has_task: false,
        } => QueueAction::NeedsHuman(
            "review feedback was found, but its durable task could not be queued".into(),
        ),
        ReviewRefresh::Reconciled { has_task: true, .. } | ReviewRefresh::Stale => {
            QueueAction::Wait
        }
        ReviewRefresh::NotWatched => action,
    }
}

/// The row's current status word, for a refresh that failed and must not change it.
fn current_status(db: &Db, key: &str) -> String {
    db.list_pr_queue()
        .unwrap_or_default()
        .into_iter()
        .find(|r| r.key == key)
        .map(|r| r.status)
        .unwrap_or_else(|| PrqStatus::Watching.as_str().to_string())
}

/// A one-line human detail for a blocker.
fn blocker_detail(b: &Blocker, f: &FetchedPr) -> String {
    match b {
        Blocker::None => "green and mergeable".into(),
        Blocker::Draft => "draft — mark it ready for review".into(),
        Blocker::Ci(names) => format!("failing: {}", names.join(", ")),
        Blocker::ChecksPending => "checks still running".into(),
        Blocker::Conflict => format!("conflicts with / behind {}", f.pr.base_ref_name),
        Blocker::ChangesRequested => {
            let n = f.threads.iter().filter(|t| !t.resolved).count();
            format!("changes requested ({n} unresolved thread(s))")
        }
        Blocker::AwaitingReview => "awaiting review".into(),
        Blocker::Closed => "closed on the forge".into(),
    }
}

fn merge_method(m: PrMergeMethod) -> MergeMethod {
    match m {
        PrMergeMethod::Squash => MergeMethod::Squash,
        PrMergeMethod::Merge => MergeMethod::Merge,
        PrMergeMethod::Rebase => MergeMethod::Rebase,
    }
}

fn describe(e: &ForgeError) -> String {
    e.describe()
}

/// Build the task variables and render the prompt for a PR blocker.
///
/// The mapping (which blocker fills which
/// variables) is unit-testable without spawning anything.
#[cfg(test)]
fn compose(
    cfg: &PrQueueConfig,
    kind: TaskKind,
    worktree: &str,
    item: &PrItem,
    fetched: &FetchedPr,
    blocker: &Blocker,
) -> Option<(TaskVars, String)> {
    compose_with_log(cfg, kind, worktree, item, fetched, blocker, None)
}

/// Build the task variables and render a PR prompt, optionally replacing the
/// usual check-URL evidence with a bounded CI-log excerpt.  The CI refresh
/// owns log redaction; this function still accepts only cache-shaped text so
/// the existing prompt renderer remains the one prompt seam.
pub(crate) fn compose_with_log(
    cfg: &PrQueueConfig,
    kind: TaskKind,
    worktree: &str,
    item: &PrItem,
    fetched: &FetchedPr,
    blocker: &Blocker,
    log: Option<&str>,
) -> Option<(TaskVars, String)> {
    let pr = &fetched.pr;
    let mut vars = TaskVars::new()
        .set("branch", &item.branch)
        .set("base", &pr.base_ref_name)
        .set("worktree", worktree)
        .set("pr_number", item.number.to_string())
        .set("pr_url", &pr.url)
        .set("pr_title", &pr.title);

    match kind {
        TaskKind::PrCiFailure => {
            let names = match blocker {
                Blocker::Ci(n) => n.join(", "),
                _ => String::new(),
            };
            let evidence = log
                .map(str::to_owned)
                .unwrap_or_else(|| check_urls(fetched));
            vars = vars
                .set("checks", names)
                // The forge's rollup carries no log text.  When the CI cache has
                // evidence use it; otherwise retain the established URL
                // fallback instead of inventing output it can't see.
                .set("log", evidence);
        }
        TaskKind::PrReview => {
            vars = vars.set("threads", format_threads(&fetched.threads));
        }
        // The conflict prompt needs only the identity vars set above.
        _ => {}
    }

    match thegn_core::agent_task::render_kind_prompt(kind, cfg.prompts.resolve(kind), &vars) {
        Ok(p) => Some((vars, p)),
        Err(e) => {
            tracing::warn!(
                target: "thegn::prq",
                kind = %kind,
                error = %e,
                "pr queue: prompt template is invalid; not dispatching"
            );
            None
        }
    }
}

fn pr_ci_log_evidence(
    db: &Db,
    worktree: &str,
    head: &str,
    current_context: Option<&str>,
) -> Option<String> {
    let entries = match db.list_ci_logs(&GitLoc::worktree_cache_key(Path::new(worktree))) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::debug!(
                target: "thegn::prq",
                %error,
                "could not read cached CI logs for the PR prompt"
            );
            return None;
        }
    };
    let entries = entries
        .into_iter()
        .filter(|entry| thegn_core::ci_log::cached_log_context_matches(entry, current_context))
        .collect::<Vec<_>>();
    thegn_core::ci_log::pr_repair_excerpt(
        &entries,
        head,
        thegn_core::agent_task::input_max_bytes(TaskKind::PrCiFailure, "log"),
    )
}

/// Where the agent can read the failing runs. Bounded so a repo with dozens of
/// checks cannot bloat the prompt.
fn check_urls(f: &FetchedPr) -> String {
    use thegn_core::forge::model::{Bucket, check_bucket};
    let mut out = String::new();
    for c in
        f.pr.status_check_rollup
            .iter()
            .filter(|c| check_bucket(c) == Bucket::Fail)
            .take(5)
    {
        let name = if c.name.trim().is_empty() {
            "check"
        } else {
            &c.name
        };
        match c.details_url.as_deref() {
            Some(u) if !u.is_empty() => {
                writeln!(out, "  - {name}: {u}").expect("writing to String cannot fail")
            }
            _ => writeln!(out, "  - {name}").expect("writing to String cannot fail"),
        }
    }
    if out.is_empty() {
        out.push_str("  (no failing check details available — inspect CI directly)\n");
    }
    out
}

/// Unresolved review threads, as prompt text. Bounded for the same reason.
fn format_threads(threads: &[ReviewThreadRow]) -> String {
    let mut out = String::new();
    for t in threads.iter().filter(|t| !t.resolved).take(20) {
        let where_ = match t.line {
            Some(l) if !t.path.is_empty() => format!("{}:{l}", t.path),
            _ if !t.path.is_empty() => t.path.clone(),
            _ => "(general)".to_string(),
        };
        writeln!(out, "  - {} on {where_}: {}", t.author, t.snippet)
            .expect("writing to String cannot fail");
    }
    if out.is_empty() {
        out.push_str("  (no unresolved threads found)\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::PrMergeMode;
    use thegn_core::forge::model::PrStatus;

    fn uncontained_config() -> Config {
        Config {
            sandbox: thegn_core::config::SandboxConfig {
                isolation_floor: Some(thegn_core::config::IsolationFloor::Off),
                // Uncontained fixture: a `sealed` profile refuses a host run.
                profile: thegn_core::config::SandboxProfile::Hardened,
                ..thegn_core::config::SandboxConfig::default()
            },
            ..Config::default()
        }
    }

    fn cfg() -> PrQueueConfig {
        PrQueueConfig {
            enabled: true,
            // Fixture agents run uncontained (`uncontained_config()`); a
            // contained agent needs a container runtime these tests lack.
            agent_sandbox: false,
            // The own-PR gate needs a real origin and a forge proof; tests
            // built on the authorship `Fixture` opt in.
            own_prs_only: false,
            ..PrQueueConfig::default()
        }
    }

    #[test]
    fn checkout_matches_requires_a_known_exact_branch() {
        assert!(checkout_matches(Some("feat"), "feat"));
        assert!(!checkout_matches(Some("other"), "feat"));
        assert!(!checkout_matches(None, "feat"));
    }

    #[expect(clippy::disallowed_methods)]
    fn git_repo_on_branch(dir: &Path, branch: &str) {
        thegn_core::fsperm::restrict_dir_to_owner(dir).unwrap();
        let git = |args: &[&str]| {
            let status = thegn_core::util::git_cmd(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed in {}", dir.display());
        };
        git(&["-c", "commit.gpgsign=false", "init"]);
        git(&["config", "user.email", "queue-test@example.invalid"]);
        git(&["config", "user.name", "Queue Test"]);
        std::fs::write(dir.join("tracked"), "fixture\n").unwrap();
        git(&["add", "tracked"]);
        git(&["-c", "commit.gpgsign=false", "commit", "-m", "fixture"]);
        git(&["checkout", "-b", branch]);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the test fixture runs a hermetic git remote command"
    )]
    fn enqueue_pr_with_checkout(
        dir: &tempfile::TempDir,
        db: &Db,
        number: u64,
        branch: &str,
        pr_url: &str,
    ) -> (std::path::PathBuf, PrItem) {
        let checkout = dir.path().join(format!("checkout-{number}"));
        std::fs::create_dir(&checkout).unwrap();
        git_repo_on_branch(&checkout, branch);
        let suffix = format!("/pull/{number}");
        let repo_url = pr_url
            .strip_suffix(suffix.as_str())
            .expect("fixture PR URL ends with its number");
        let git = thegn_core::util::git_cmd(&checkout)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["remote", "add", "origin", repo_url])
            .status()
            .unwrap();
        assert!(
            git.success(),
            "could not set origin for {}",
            checkout.display()
        );
        let checkout = checkout.canonicalize().unwrap();
        let checkout_s = checkout.to_string_lossy().into_owned();
        db.enqueue_bound_pr(
            &checkout_s,
            number,
            Some(&checkout_s),
            branch,
            "main",
            "github",
            pr_url,
        )
        .unwrap();
        let row = db
            .list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.number == number)
            .expect("fixture row was persisted with its bound identity");
        (checkout, PrItem::from(&row))
    }

    #[test]
    fn checkout_branch_mismatch_holds_before_spending_attempt_or_running_agent() {
        let (dir, db) = temp_db("prq-wrong-checkout");
        let checkout = dir.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        git_repo_on_branch(&checkout, "other");
        let checkout = checkout.canonicalize().unwrap();
        let checkout_s = checkout.to_string_lossy().into_owned();
        db.enqueue_bound_pr(
            "/repo",
            7,
            Some(&checkout_s),
            "feat",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .unwrap();
        let sentinel = dir.path().join("agent-must-not-run");
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Ci];
        config.own_prs_only = false;
        config.pause_on_foreign_push = false;
        config.agent_command = format!("touch {}", sentinel.display());
        let forge = FakeForge::new(Some(failing_ci_pr("abc")));
        let row = db.list_pr_queue().unwrap().remove(0);
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        let row = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(out.needs_human, vec![7]);
        assert!(!sentinel.exists());
        assert_eq!(row.agent_attempts, 0);
        assert_eq!(row.status, PrqStatus::NeedsHuman.as_str());
        let detail = row.detail.unwrap();
        assert!(
            detail.contains("queued checkout branch changed; run `thegn pr queue rebind --pr 7`"),
            "{detail}"
        );
    }

    #[test]
    fn identity_mismatch_and_unbound_rows_hold_before_any_effect_or_attempt_change() {
        for (label, bound_url, fetched_url) in [
            (
                "project-swap",
                Some("https://github.com/me/repo/pull/7"),
                "https://github.com/other/repo/pull/7",
            ),
            ("unbound", None, "https://github.com/me/repo/pull/7"),
        ] {
            let (dir, db) = temp_db(&format!("prq-identity-{label}"));
            if let Some(url) = bound_url {
                db.enqueue_bound_pr("/repo", 7, Some("/w/feat"), "feat", "main", "github", url)
                    .unwrap();
            } else {
                db.enqueue_pr("/repo", 7, Some("/w/feat"), "feat", "main", "github")
                    .unwrap();
            }
            let saved = db.list_pr_queue().unwrap().remove(0);
            db.set_pr_agent_attempts(&saved.key, 1).unwrap();
            let row = db.list_pr_queue().unwrap().remove(0);
            let forge = FakeForge::new(Some(failing_ci_pr("abc")));
            forge.pr.lock().unwrap().as_mut().unwrap().url = fetched_url.into();
            let mut config = cfg();
            config.watch = vec![PrWatchKind::Ci];
            config.own_prs_only = false;
            let sentinel = dir.path().join("agent-must-not-run");
            config.agent_command = format!("touch {}", sentinel.display());
            let out = drive_queue(
                &config,
                &Config::default(),
                &forge,
                Path::new("/repo"),
                &db,
                vec![PrItem::from(&row)],
                |_| {},
            );
            let held = db.list_pr_queue().unwrap().remove(0);
            assert_eq!(out.needs_human, vec![7], "{label}");
            assert_eq!(held.status, "needs_human", "{label}");
            assert_eq!(held.agent_attempts, 1, "{label}");
            assert_eq!(held.ci_rerun_head, None, "{label}");
            assert!(
                out.warnings
                    .iter()
                    .any(|warning| warning.contains("identity"))
            );
            assert!(
                forge
                    .calls()
                    .iter()
                    .all(|call| { !call.starts_with("merge") && !call.starts_with("rerun") }),
                "{label}: {:?}",
                forge.calls()
            );
            assert!(!sentinel.exists());
        }
    }

    fn item() -> PrItem {
        PrItem {
            key: "/repo#7".into(),
            number: 7,
            status: "ready".into(),
            branch: "feat".into(),
            worktree: Some("/w/feat".into()),
            agent_attempts: 0,
            last_head_oid: Some("abc".into()),
            forge: "github".into(),
            pr_url: Some("https://github.com/me/repo/pull/7".into()),
            checkout_gen: 0,
        }
    }

    /// Persist the authorization used by driver tests, then pass the exact row
    /// snapshot the production queue loader would construct.
    fn saved_bound_item(dir: &tempfile::TempDir, db: &Db, mut item: PrItem) -> PrItem {
        let checkout = dir.path().join("checkout-feat");
        if item.worktree.is_some() {
            if !checkout.exists() {
                std::fs::create_dir(&checkout).unwrap();
                git_repo_on_branch(&checkout, &item.branch);
            }
            item.worktree = Some(
                checkout
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        db.enqueue_bound_pr(
            "/repo",
            item.number,
            item.worktree.as_deref(),
            &item.branch,
            "main",
            &item.forge,
            item.pr_url
                .as_deref()
                .expect("bound driver fixture needs a PR URL"),
        )
        .unwrap();
        let rows = db.list_pr_queue().unwrap();
        let row = rows
            .iter()
            .find(|row| row.number == item.number)
            .expect("fixture row was persisted with its bound identity");
        PrItem::from(row)
    }

    fn thread(author: &str, path: &str, line: Option<u64>, resolved: bool) -> ReviewThreadRow {
        ReviewThreadRow {
            author: author.into(),
            path: path.into(),
            line,
            snippet: "please rename this".into(),
            resolved,
            created_at: String::new(),
        }
    }

    fn fetched(threads: Vec<ReviewThreadRow>) -> FetchedPr {
        FetchedPr {
            pr: PrStatus {
                number: 7,
                title: "Add widget".into(),
                state: "OPEN".into(),
                url: "https://github.com/me/repo/pull/7".into(),
                author: None,
                is_draft: false,
                head_ref_name: "feat".into(),
                head_ref_oid: "abc".into(),
                base_ref_name: "main".into(),
                mergeable: "MERGEABLE".into(),
                merge_state_status: "CLEAN".into(),
                review_decision: None,
                status_check_rollup: vec![],
                checks: Default::default(),
                ..Default::default()
            },
            threads,
        }
    }

    #[test]
    fn the_conflict_prompt_names_the_pr_and_its_base() {
        let f = fetched(vec![]);
        let (vars, p) = compose(
            &cfg(),
            TaskKind::PrConflict,
            "/w/feat",
            &item(),
            &f,
            &Blocker::Conflict,
        )
        .unwrap();
        assert_eq!(vars.get("pr_number"), Some("7"));
        assert_eq!(vars.get("base"), Some("main"));
        assert!(p.contains("#7") && p.contains("Add widget") && p.contains("main"));
        // The PR family's rules, not the merge queue's.
        assert!(p.contains("DO push") && p.contains("--force-with-lease"));
        assert!(p.contains("Do NOT merge"));
    }

    #[test]
    fn the_ci_prompt_lists_the_failing_checks() {
        let f = fetched(vec![]);
        let (vars, p) = compose(
            &cfg(),
            TaskKind::PrCiFailure,
            "/w/feat",
            &item(),
            &f,
            &Blocker::Ci(vec!["clippy".into(), "test".into()]),
        )
        .unwrap();
        assert_eq!(vars.get("checks"), Some("clippy, test"));
        assert!(p.contains("clippy, test"));
        // With no rollup details, the prompt says so instead of implying output.
        assert!(p.contains("no failing check details"));
    }

    #[test]
    fn the_ci_prompt_accepts_bounded_log_evidence() {
        let f = fetched(vec![]);
        let (_, p) = compose_with_log(
            &cfg(),
            TaskKind::PrCiFailure,
            "/w/feat",
            &item(),
            &f,
            &Blocker::Ci(vec!["test".into()]),
            Some("error: boom\ntoken=***redacted***\n"),
        )
        .unwrap();
        assert!(p.contains("error: boom"));
        assert!(p.contains("***redacted***"));
    }

    #[test]
    fn the_ci_prompt_uses_cached_log_for_the_pr_head() {
        let db = Db::open_memory().unwrap();
        db.put_ci_log(&thegn_core::ci_log::CiLogEntry {
            worktree: "/w/feat".into(),
            run_id: "11".into(),
            job_id: "22".into(),
            job_name: "test".into(),
            text: "compile ok\nerror: boom\n".into(),
            head_sha: "abc".into(),
            fetched_at: 5,
            context: "github:github.com/o/a".into(),
            ..Default::default()
        })
        .unwrap();
        let evidence = pr_ci_log_evidence(&db, "/w/feat", "abc", Some("github:github.com/o/a"));
        assert!(evidence.is_some());
        let (_, prompt) = compose_with_log(
            &cfg(),
            TaskKind::PrCiFailure,
            "/w/feat",
            &item(),
            &fetched(vec![]),
            &Blocker::Ci(vec!["test".into()]),
            evidence.as_deref(),
        )
        .unwrap();
        assert!(prompt.contains("error: boom"));
        assert!(!prompt.contains("no failing check details"));
    }

    #[test]
    fn the_ci_prompt_keeps_urls_without_cached_head_evidence() {
        let db = Db::open_memory().unwrap();
        db.put_ci_log(&thegn_core::ci_log::CiLogEntry {
            worktree: "/w/feat".into(),
            run_id: "11".into(),
            job_id: "22".into(),
            job_name: "test".into(),
            text: "compile ok\nerror: boom\n".into(),
            head_sha: "abc".into(),
            fetched_at: 5,
            context: "github:github.com/o/a".into(),
            ..Default::default()
        })
        .unwrap();
        let evidence = pr_ci_log_evidence(&db, "/w/feat", "zzz", Some("github:github.com/o/a"));
        assert!(evidence.is_none());
        let (_, prompt) = compose_with_log(
            &cfg(),
            TaskKind::PrCiFailure,
            "/w/feat",
            &item(),
            &fetched(vec![]),
            &Blocker::Ci(vec!["test".into()]),
            evidence.as_deref(),
        )
        .unwrap();
        assert!(prompt.contains("no failing check details"));
    }

    #[test]
    fn pr_ci_log_evidence_withholds_logs_from_another_provider_context() {
        let db = Db::open_memory().unwrap();
        db.put_ci_log(&thegn_core::ci_log::CiLogEntry {
            worktree: "/w/feat".into(),
            run_id: "11".into(),
            job_id: "22".into(),
            job_name: "test".into(),
            text: "error: boom\n".into(),
            head_sha: "abc".into(),
            context: "github:github.com/o/a".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(pr_ci_log_evidence(&db, "/w/feat", "abc", Some("github:github.com/o/b")).is_none());
        assert!(pr_ci_log_evidence(&db, "/w/feat", "abc", Some("github:github.com/o/a")).is_some());
        assert!(pr_ci_log_evidence(&db, "/w/feat", "abc", None).is_none());
    }

    #[test]
    fn pr_ci_log_evidence_withholds_legacy_logs_with_unknown_context() {
        let db = Db::open_memory().unwrap();
        db.put_ci_log(&thegn_core::ci_log::CiLogEntry {
            worktree: "/w/feat".into(),
            run_id: "11".into(),
            job_id: "22".into(),
            job_name: "test".into(),
            text: "error: boom\n".into(),
            head_sha: "abc".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(pr_ci_log_evidence(&db, "/w/feat", "abc", None).is_none());
        assert!(pr_ci_log_evidence(&db, "/w/feat", "abc", Some("github:github.com/o/a")).is_none());
    }

    #[test]
    fn the_review_prompt_lists_only_unresolved_threads() {
        let f = fetched(vec![
            thread("alice", "src/a.rs", Some(12), false),
            thread("bob", "src/b.rs", Some(3), true),
        ]);
        let (_, p) = compose(
            &cfg(),
            TaskKind::PrReview,
            "/w/feat",
            &item(),
            &f,
            &Blocker::ChangesRequested,
        )
        .unwrap();
        assert!(p.contains("alice") && p.contains("src/a.rs:12"));
        assert!(
            !p.contains("bob"),
            "a resolved thread is not outstanding work"
        );
        // And the agent is told to leave resolution to the reviewer.
        assert!(p.contains("Do NOT resolve"));
    }

    #[test]
    fn a_review_with_nothing_unresolved_says_so_rather_than_going_blank() {
        let f = fetched(vec![thread("bob", "x", None, true)]);
        let (_, p) = compose(
            &cfg(),
            TaskKind::PrReview,
            "/w/feat",
            &item(),
            &f,
            &Blocker::ChangesRequested,
        )
        .unwrap();
        assert!(p.contains("no unresolved threads"));
    }

    #[test]
    fn a_custom_template_replaces_the_builtin() {
        let mut c = cfg();
        c.prompts.conflict = "rebase {branch} onto {base} for #{pr_number}".into();
        let f = fetched(vec![]);
        let (_, p) = compose(
            &c,
            TaskKind::PrConflict,
            "/w/feat",
            &item(),
            &f,
            &Blocker::Conflict,
        )
        .unwrap();
        assert_eq!(p, "rebase feat onto main for #7");
    }

    #[test]
    fn a_broken_template_refuses_to_dispatch() {
        let mut c = cfg();
        c.prompts.review = "{nope}".into();
        let f = fetched(vec![]);
        assert!(
            compose(
                &c,
                TaskKind::PrReview,
                "/w/feat",
                &item(),
                &f,
                &Blocker::ChangesRequested
            )
            .is_none(),
            "a typo'd placeholder must not reach the agent as a blank"
        );
    }

    #[test]
    fn empty_or_stale_aggregate_review_never_launches_a_generic_agent() {
        let dispatch = QueueAction::DispatchAgent(TaskKind::PrReview);
        assert!(matches!(
            suppress_aggregate_review_dispatch(
                dispatch.clone(),
                &Blocker::ChangesRequested,
                ReviewRefresh::Reconciled {
                    actionable: false,
                    has_task: false,
                },
            ),
            QueueAction::NeedsHuman(reason) if reason.contains("no actionable")
        ));
        assert_eq!(
            suppress_aggregate_review_dispatch(
                dispatch,
                &Blocker::ChangesRequested,
                ReviewRefresh::Stale,
            ),
            QueueAction::Wait
        );
    }

    #[test]
    fn blocker_details_are_human_readable() {
        let f = fetched(vec![
            thread("a", "x", None, false),
            thread("b", "y", None, false),
        ]);
        assert!(blocker_detail(&Blocker::Ci(vec!["t".into()]), &f).contains("failing: t"));
        assert!(blocker_detail(&Blocker::Conflict, &f).contains("main"));
        assert!(blocker_detail(&Blocker::ChangesRequested, &f).contains("2 unresolved"));
        assert!(blocker_detail(&Blocker::Draft, &f).contains("draft"));
        assert!(blocker_detail(&Blocker::None, &f).contains("mergeable"));
    }

    #[test]
    fn a_failing_row_backs_off_and_a_success_clears_it() {
        // Distinct key per test run: the registry is process-global.
        let key = "/repo#backoff-test";
        let now = 1_000i64;
        assert!(!backoff_active(key, now), "clean row is never in backoff");

        let w1 = record_failure(key, now, 60);
        assert!(w1 > 0, "a failure must arm a window");
        assert!(backoff_active(key, now), "armed window skips the row");
        assert!(
            !backoff_active(key, now + w1 as i64),
            "the window expires rather than sticking"
        );

        // Consecutive failures widen it, so a forge outage isn't re-hammered.
        let w2 = record_failure(key, now, 60);
        assert!(w2 > w1, "backoff must grow: {w1} → {w2}");

        record_success(key);
        assert!(!backoff_active(key, now), "a good fetch clears the window");
        // ...and the failure count resets, so the next blip starts small again.
        assert_eq!(record_failure(key, now, 60), w1);
        record_success(key);
    }

    #[test]
    fn pr_queue_read_failure_is_not_an_empty_queue() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.sqlite");
        let db = Db::open_at(&path).unwrap();
        db.enqueue_bound_pr(
            "/repo",
            7,
            None,
            "feat",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .unwrap();
        assert_eq!(rows_for_repo(&db, Path::new("/repo")).unwrap().len(), 1);
        assert!(rows_for_repo(&db, Path::new("/other")).unwrap().is_empty());
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE pr_queue")
            .unwrap();
        assert!(rows_for_repo(&db, Path::new("/repo")).is_err());
    }

    #[test]
    fn backoff_windows_use_the_clock_at_each_row_not_at_pass_start() {
        // Distinct keys: the backoff registry is process-global.
        let slow = PrItem {
            key: "/repo#clock-per-row-slow".into(),
            ..item()
        };
        let later = PrItem {
            key: "/repo#clock-per-row-later".into(),
            number: 8,
            pr_url: Some("https://github.com/me/repo/pull/8".into()),
            ..item()
        };
        // The first row's forge call outlasts that window.
        let forge = FakeForge::new(None).with_status_delay(std::time::Duration::from_millis(2100));
        let (_dir, db) = temp_db("prq-clock-per-row");
        // Arm `later`'s window after setup. Two seconds leaves room for a
        // boundary immediately after sampling while remaining shorter than
        // the first row's 2.1-second forge call.
        let start = thegn_core::util::now();
        let wait = record_failure(&later.key, start, 60);
        record_success(&later.key);
        assert_eq!(
            record_failure(&later.key, start + 2 - wait as i64, 60),
            wait
        );
        assert!(backoff_active(&later.key, start));
        let _ = drive_queue(
            &cfg(),
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![slow.clone(), later.clone()],
            |_| {},
        );
        let calls = forge.calls();
        record_success(&slow.key);
        record_success(&later.key);
        assert!(
            calls.iter().any(|c| c == "pr_status Number(8)"),
            "an expired window must not skip the row: {calls:?}"
        );
    }

    #[test]
    fn slow_fetch_failure_starts_backoff_when_the_failure_is_observed() {
        let key = "/repo#slow-fetch-failure";
        record_success(key);
        let (dir, db) = temp_db("prq-slow-fetch-failure");
        let failed = saved_bound_item(
            &dir,
            &db,
            PrItem {
                key: key.into(),
                ..item()
            },
        );
        let forge =
            FakeForge::new(None).with_status_delay(std::time::Duration::from_millis(15_100));
        let mut config = cfg();
        config.poll_interval_secs = 15;

        let first = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![failed.clone()],
            |_| {},
        );
        assert_eq!(forge.calls().len(), 1);
        assert_eq!(first.warnings.len(), 1);

        let second = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![failed],
            |_| {},
        );
        assert!(second.warnings.is_empty());
        assert_eq!(
            forge.calls().len(),
            1,
            "the immediate pass must skip the row"
        );
        record_success(key);
    }

    #[test]
    fn merge_methods_map_across() {
        assert_eq!(merge_method(PrMergeMethod::Squash), MergeMethod::Squash);
        assert_eq!(merge_method(PrMergeMethod::Merge), MergeMethod::Merge);
        assert_eq!(merge_method(PrMergeMethod::Rebase), MergeMethod::Rebase);
    }

    #[test]
    fn check_urls_are_bounded_and_prefer_details_links() {
        use thegn_core::forge::model::CheckRun;
        let mk = |n: &str, url: Option<&str>| CheckRun {
            name: n.into(),
            status: "COMPLETED".into(),
            conclusion: Some("FAILURE".into()),
            state: None,
            workflow_name: None,
            details_url: url.map(String::from),
            started_at: None,
            completed_at: None,
        };
        let mut f = fetched(vec![]);
        f.pr.status_check_rollup = (0..9).map(|i| mk(&format!("c{i}"), Some("u"))).collect();
        let s = check_urls(&f);
        assert_eq!(s.lines().count(), 5, "bounded so the prompt can't bloat");
        assert!(s.contains("c0: u"));
    }

    // ---- the fake forge the trait was written for ----------------------------

    /// Records every call; answers `fetch` with a configurable PR.
    struct FakeForge {
        pr: std::sync::Mutex<Option<PrStatus>>,
        conversation: std::sync::Mutex<Option<thegn_core::forge::model::PrConversation>>,
        calls: std::sync::Mutex<Vec<String>>,
        status_sequence: std::sync::Mutex<Vec<PrStatus>>,
        status_hook: std::sync::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
        rerun_count: std::sync::atomic::AtomicU32,
        rerun_error: std::sync::atomic::AtomicBool,
        merge_error: std::sync::Mutex<Option<ForgeError>>,
        merge_head_after: std::sync::Mutex<Option<String>>,
        queue_on_merge: std::sync::atomic::AtomicBool,
        confirm_direct: std::sync::atomic::AtomicBool,
        expected_head_cap: std::sync::atomic::AtomicBool,
        on_first_status: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,

        /// One-shot delay before the next `pr_status` answer (a slow forge).
        status_delay: std::sync::Mutex<Option<std::time::Duration>>,
        close_on_merge: std::sync::atomic::AtomicBool,
    }
    impl FakeForge {
        fn new(pr: Option<PrStatus>) -> Self {
            FakeForge {
                pr: std::sync::Mutex::new(pr),
                conversation: std::sync::Mutex::new(Some(Default::default())),
                calls: Default::default(),
                status_sequence: Default::default(),
                status_hook: Default::default(),
                rerun_count: std::sync::atomic::AtomicU32::new(0),
                rerun_error: std::sync::atomic::AtomicBool::new(false),
                merge_error: Default::default(),
                merge_head_after: Default::default(),
                queue_on_merge: std::sync::atomic::AtomicBool::new(false),
                confirm_direct: std::sync::atomic::AtomicBool::new(true),
                expected_head_cap: std::sync::atomic::AtomicBool::new(true),
                on_first_status: Default::default(),

                status_delay: Default::default(),
                close_on_merge: std::sync::atomic::AtomicBool::new(false),
            }
        }
        /// Run `hook` on the first `pr_status` call, i.e. after the pass's
        /// top-of-loop lease check, to model a concurrent writer.
        fn on_first_status(self, hook: impl FnOnce() + Send + 'static) -> Self {
            *self.on_first_status.lock().unwrap() = Some(Box::new(hook));
            self
        }

        fn with_status_delay(self, delay: std::time::Duration) -> Self {
            *self.status_delay.lock().unwrap() = Some(delay);
            self
        }
        fn with_conversation(self, conversation: thegn_core::forge::model::PrConversation) -> Self {
            *self.conversation.lock().unwrap() = Some(conversation);
            self
        }
        fn fail_conversation(self) -> Self {
            *self.conversation.lock().unwrap() = None;
            self
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn with_rerun_count(self, count: u32) -> Self {
            self.rerun_count
                .store(count, std::sync::atomic::Ordering::SeqCst);
            self
        }
        fn with_status_sequence(self, sequence: Vec<PrStatus>) -> Self {
            *self.status_sequence.lock().unwrap() = sequence;
            self
        }
        fn with_status_hook(self, hook: std::sync::Arc<dyn Fn() + Send + Sync>) -> Self {
            *self.status_hook.lock().unwrap() = Some(hook);
            self
        }
        fn with_rerun_error(self) -> Self {
            self.rerun_error
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self
        }
        fn with_merge_error(self, error: ForgeError) -> Self {
            *self.merge_error.lock().unwrap() = Some(error);
            self
        }
        fn with_server_queue(self) -> Self {
            self.queue_on_merge
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self
        }
        fn with_merge_head_after(self, head: &str) -> Self {
            *self.merge_head_after.lock().unwrap() = Some(head.into());
            self
        }
        fn without_direct_confirmation(self) -> Self {
            self.confirm_direct
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self
        }
        /// The PR is closed (unmerged) concurrently with the merge request.
        fn closing_on_merge(self) -> Self {
            self.close_on_merge
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self
        }
        fn without_expected_head_cap(self) -> Self {
            self.expected_head_cap
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self
        }
        fn record(&self, s: impl Into<String>) {
            self.calls.lock().unwrap().push(s.into());
        }
    }
    impl thegn_core::seam::Probe for FakeForge {
        fn probe(&self) -> thegn_core::seam::ProbeReport {
            thegn_core::seam::ProbeReport::new(
                "forge",
                "fake",
                thegn_core::seam::Availability::Ready,
            )
        }
    }
    impl Forge for FakeForge {
        fn id(&self) -> &'static str {
            "github"
        }
        fn caps(&self) -> thegn_core::forge::ForgeCaps {
            thegn_core::forge::ForgeCaps {
                merge_expected_head: self
                    .expected_head_cap
                    .load(std::sync::atomic::Ordering::SeqCst),
                ..thegn_core::forge::ForgeCaps::ALL
            }
        }
        fn repo_ref(&self, _: &GitLoc) -> Option<thegn_core::forge::RepoRef> {
            None
        }
        fn pr_status(&self, _: &GitLoc, pr: PrRef) -> Result<PrStatus, ForgeError> {
            self.record(format!("pr_status {pr:?}"));
            let hook = self.on_first_status.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }

            if let Some(delay) = self.status_delay.lock().unwrap().take() {
                std::thread::sleep(delay);
            }
            if let Some(hook) = self.status_hook.lock().unwrap().as_ref() {
                hook();
            }
            let status = {
                let mut sequence = self.status_sequence.lock().unwrap();
                (!sequence.is_empty()).then(|| sequence.remove(0))
            };
            if let Some(status) = status {
                return Ok(status);
            }
            self.pr.lock().unwrap().clone().ok_or(ForgeError::NoPr)
        }
        fn pr_list(
            &self,
            _: &GitLoc,
            _: usize,
        ) -> Result<Vec<thegn_core::forge::model::PrHeader>, ForgeError> {
            Ok(vec![])
        }
        fn merge_pr(
            &self,
            _: &GitLoc,
            pr: PrRef,
            method: MergeMethod,
            delete_branch: bool,
            expected_head: Option<&str>,
            auto: bool,
        ) -> Result<(), ForgeError> {
            self.record(format!(
                "merge {pr:?} {method:?} del={delete_branch} head={expected_head:?} auto={auto}"
            ));
            if let Some(head) = self.merge_head_after.lock().unwrap().take()
                && let Some(status) = self.pr.lock().unwrap().as_mut()
            {
                status.head_ref_oid = head;
            }
            if self
                .close_on_merge
                .load(std::sync::atomic::Ordering::SeqCst)
                && let Some(status) = self.pr.lock().unwrap().as_mut()
            {
                status.state = "CLOSED".into();
                return Ok(());
            }
            if let Some(error) = self.merge_error.lock().unwrap().clone() {
                return Err(error);
            }
            if self
                .queue_on_merge
                .load(std::sync::atomic::Ordering::SeqCst)
                && let Some(status) = self.pr.lock().unwrap().as_mut()
            {
                status.merge_state_status = "QUEUED".into();
            }
            if !auto
                && self
                    .confirm_direct
                    .load(std::sync::atomic::Ordering::SeqCst)
                && let Some(status) = self.pr.lock().unwrap().as_mut()
            {
                status.state = "MERGED".into();
            }
            Ok(())
        }
        fn rerun_failed(&self, _: &GitLoc, pr: PrRef) -> Result<u32, ForgeError> {
            self.record(format!("rerun {pr:?}"));
            if self.rerun_error.load(std::sync::atomic::Ordering::SeqCst) {
                Err(ForgeError::Offline)
            } else {
                Ok(self.rerun_count.load(std::sync::atomic::Ordering::SeqCst))
            }
        }
        fn whoami(&self, _: &GitLoc) -> Result<String, ForgeError> {
            self.record("whoami");
            Ok("me".into())
        }
        fn conversation(
            &self,
            _: &GitLoc,
            _: &thegn_core::forge::RepoRef,
            _: u64,
        ) -> Result<thegn_core::forge::model::PrConversation, ForgeError> {
            self.record("conversation");
            self.conversation
                .lock()
                .unwrap()
                .clone()
                .ok_or(ForgeError::Offline)
        }
        fn pr_diff(
            &self,
            _: &GitLoc,
            _: PrRef,
        ) -> Result<thegn_core::forge::model::PrDiff, ForgeError> {
            self.record("pr_diff");
            Ok(Default::default())
        }
    }

    fn green_pr() -> PrStatus {
        let mut pr = fetched(vec![]).pr;
        pr.review_decision = Some("APPROVED".into());
        pr
    }

    fn requested_pr() -> PrStatus {
        let mut pr = fetched(vec![]).pr;
        pr.review_decision = Some("CHANGES_REQUESTED".into());
        pr
    }

    fn failing_ci_pr(head: &str) -> PrStatus {
        let mut pr = fetched(vec![]).pr;
        pr.head_ref_oid = head.into();
        pr.status_check_rollup = vec![thegn_core::forge::model::CheckRun {
            name: "test".into(),
            status: "COMPLETED".into(),
            conclusion: Some("FAILURE".into()),
            state: None,
            workflow_name: None,
            details_url: None,
            started_at: None,
            completed_at: None,
        }];
        pr
    }

    fn review_conversation(body: &str) -> thegn_core::forge::model::PrConversation {
        use thegn_core::forge::model::{PrComment, PrConversation, ReviewThread};
        PrConversation {
            threads: vec![ReviewThread {
                id: "thread-7".into(),
                path: "src/lib.rs".into(),
                line: Some(42),
                comments: vec![PrComment {
                    id: "comment-1".into(),
                    author: "reviewer".into(),
                    body: body.into(),
                    created_at: "2026-08-30T00:00:00Z".into(),
                }],
                ..ReviewThread::default()
            }],
            ..PrConversation::default()
        }
    }

    fn temp_db(name: &str) -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join(format!("{name}.db"))).unwrap();
        (dir, db)
    }

    fn enqueue_merge_test_row(dir: &tempfile::TempDir, db: &Db) -> PrQueueRow {
        let item = saved_bound_item(dir, db, item());
        db.update_pr_status(&item.key, "ready", None, None, Some("abc"))
            .unwrap();
        db.list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.key == item.key)
            .unwrap()
    }

    #[test]
    fn compose_bounds_large_pr_log_and_review_threads() {
        let mut config = cfg();
        config.own_prs_only = false;
        let mut pr = fetched(vec![thread("reviewer", "src/lib.rs", Some(1), false)]);
        pr.pr.title = "P".repeat(40_000);
        let ci = compose_with_log(
            &config,
            TaskKind::PrCiFailure,
            "/w/feat",
            &item(),
            &pr,
            &Blocker::Ci(vec!["test".into()]),
            Some(&"L".repeat(40_000)),
        )
        .unwrap()
        .1;
        assert!(ci.len() <= thegn_core::agent_task::MAX_RENDERED_PROMPT_BYTES);
        assert!(ci.contains("task data omitted"));

        let mut review_pr = fetched(vec![thread("reviewer", "src/lib.rs", Some(1), false)]);
        review_pr.threads[0].snippet = "R".repeat(40_000);
        let (_, review) = compose_with_log(
            &config,
            TaskKind::PrReview,
            "/w/feat",
            &item(),
            &review_pr,
            &Blocker::ChangesRequested,
            None,
        )
        .unwrap();
        assert!(review.contains("src/lib.rs"));
        assert!(review.contains("task data omitted"));
        assert!(review.len() <= thegn_core::agent_task::MAX_RENDERED_PROMPT_BYTES);
    }

    #[test]
    fn own_pr_denial_never_reruns_ci_spends_budget_or_launches_an_agent() {
        for mismatched_number in [false, true] {
            use crate::pr_authorship::tests::Fixture;
            use std::sync::atomic::Ordering;
            let fixture = Fixture::new();
            let path = fixture.dir.path().to_str().unwrap();
            let db = Db::open_at(&fixture.dir.path().join("queue.db")).unwrap();
            db.enqueue_bound_pr(
                path,
                7,
                Some(path),
                "fixture",
                "main",
                "github",
                "https://github.com/organization/project/pull/7",
            )
            .unwrap();
            let sentinel = fixture.dir.path().join("agent-must-not-run");
            let mut cfg = cfg();
            cfg.watch = vec![PrWatchKind::Ci];
            cfg.agent_command = format!("touch {}", sentinel.display());
            cfg.own_prs_only = true;
            let mut proof = fixture.proof.clone();
            if mismatched_number {
                proof.number = 8;
                proof.pr_id = "PR_8".into();
            } else {
                proof.viewer.id = "U_other".into();
            }
            let mut forge = fixture.forge(vec![proof]);
            if mismatched_number {
                forge.pr.number = 8;
                forge.pr.url = "https://github.com/organization/project/pull/8".into();
            }
            forge.pr.status_check_rollup = vec![
                serde_json::from_value(serde_json::json!({"name":"test", "conclusion":"FAILURE"}))
                    .unwrap(),
            ];
            let items = db
                .list_pr_queue()
                .unwrap()
                .iter()
                .map(PrItem::from)
                .collect();
            let out = drive_queue(
                &cfg,
                &Config::default(),
                &forge,
                fixture.dir.path(),
                &db,
                items,
                |_| {},
            );
            let expected_warning = if mismatched_number {
                "identity"
            } else {
                "own-PR automation held"
            };
            assert!(
                out.warnings.iter().any(|s| s.contains(expected_warning)),
                "{out:?}"
            );
            assert_eq!(
                forge.proof_calls.load(Ordering::SeqCst),
                usize::from(!mismatched_number)
            );
            assert_eq!(forge.reruns.load(Ordering::SeqCst), 0);
            assert_eq!(db.list_pr_queue().unwrap()[0].agent_attempts, 0);
            assert!(!sentinel.exists());
        }
    }

    /// Drive one green, approved PR through the merge arm with `own_prs_only`
    /// on. `proofs` are the forge's successive authorship answers.
    fn drive_green_own_only(
        fixture: &crate::pr_authorship::tests::Fixture,
        mode: PrMergeMode,
        proofs: Vec<thegn_core::forge::authorship::PrAuthorship>,
    ) -> (
        crate::pr_authorship::tests::FakeForge,
        PrOutcome,
        PrQueueRow,
        Vec<String>,
    ) {
        let path = fixture.dir.path().to_str().unwrap();
        let db = &fixture.db;
        db.enqueue_bound_pr(
            path,
            7,
            Some(path),
            "fixture",
            "main",
            "github",
            &fixture.pr.url,
        )
        .unwrap();
        let mut config = cfg();
        config.own_prs_only = true;
        config.merge_mode = mode;
        let mut forge = fixture.forge(proofs);
        let green = green_pr();
        forge.pr.review_decision = green.review_decision;
        forge.pr.mergeable = green.mergeable;
        forge.pr.merge_state_status = green.merge_state_status;
        forge.pr.status_check_rollup = green.status_check_rollup;
        assert_eq!(pr_queue::classify(&forge.pr, &config), Blocker::None);
        let items = db
            .list_pr_queue()
            .unwrap()
            .iter()
            .map(PrItem::from)
            .collect();
        let mut steps = Vec::new();
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            fixture.dir.path(),
            db,
            items,
            |step| steps.push(step.status.to_owned()),
        );
        let row = db.list_pr_queue().unwrap().remove(0);
        (forge, out, row, steps)
    }

    #[test]
    fn own_prs_only_never_merges_or_arms_auto_merge_on_a_foreign_pr() {
        use crate::pr_authorship::tests::Fixture;
        use std::sync::atomic::Ordering;
        for mode in [PrMergeMode::AutoMerge, PrMergeMode::Thegn] {
            let fixture = Fixture::new();
            let mut foreign = fixture.proof.clone();
            foreign.viewer.id = "U_other".into();
            let (forge, out, row, steps) = drive_green_own_only(&fixture, mode, vec![foreign]);
            assert_eq!(forge.merges.load(Ordering::SeqCst), 0, "{mode:?}");
            assert_eq!(out.ready, vec![7], "{out:?}");
            assert!(out.merged.is_empty(), "{out:?}");
            assert!(out.auto_merge_armed.is_empty(), "{out:?}");
            assert!(
                out.warnings.iter().any(|w| w.contains("own_prs_only")),
                "{out:?}"
            );
            assert_eq!(row.status, PrqStatus::Ready.as_str());
            assert!(row.detail.unwrap().contains("merge it yourself"));
            assert_eq!(steps, [PrqStatus::Ready.as_str()]);
        }
    }

    #[test]
    fn own_prs_only_still_arms_auto_merge_on_an_own_pr() {
        use crate::pr_authorship::tests::Fixture;
        use std::sync::atomic::Ordering;
        let fixture = Fixture::new();
        let (forge, out, row, _) = drive_green_own_only(
            &fixture,
            PrMergeMode::AutoMerge,
            vec![fixture.proof.clone()],
        );
        assert_eq!(forge.merges.load(Ordering::SeqCst), 1);
        assert_eq!(out.auto_merge_armed, vec![7], "{out:?}");
        assert_eq!(row.status, PrqStatus::Ready.as_str());
        // Admission, then the re-check just before the merge.
        assert_eq!(forge.proof_calls.load(Ordering::SeqCst), 2);

        let fixture = Fixture::new();
        let (forge, out, row, _) =
            drive_green_own_only(&fixture, PrMergeMode::Thegn, vec![fixture.proof.clone()]);
        assert_eq!(forge.merges.load(Ordering::SeqCst), 1);
        assert_eq!(out.merge_requested, vec![7], "{out:?}");
        assert_eq!(row.status, PrqStatus::Merging.as_str());
    }

    #[test]
    fn own_prs_only_merge_revalidation_holds_before_the_forge_mutation() {
        use crate::pr_authorship::tests::Fixture;
        use std::sync::atomic::Ordering;
        let fixture = Fixture::new();
        let mut foreign = fixture.proof.clone();
        foreign.viewer.id = "U_other".into();
        let (forge, out, row, steps) = drive_green_own_only(
            &fixture,
            PrMergeMode::Thegn,
            vec![fixture.proof.clone(), foreign],
        );
        assert_eq!(forge.proof_calls.load(Ordering::SeqCst), 2);
        assert_eq!(forge.merges.load(Ordering::SeqCst), 0);
        assert_eq!(out.ready, vec![7], "{out:?}");
        // The row was reserved as `merging` and must not stay there.
        assert_eq!(
            steps,
            [PrqStatus::Merging.as_str(), PrqStatus::Ready.as_str()]
        );
        assert_eq!(row.status, PrqStatus::Ready.as_str());
    }

    #[test]
    fn after_agent_identity_change_holds_the_row_needs_human() {
        use crate::pr_authorship::tests::Fixture;
        use std::sync::atomic::Ordering;

        let fixture = Fixture::new();
        let path = fixture.dir.path().to_str().unwrap();
        let db = &fixture.db;
        db.enqueue_bound_pr(
            path,
            7,
            Some(path),
            "fixture",
            "main",
            "github",
            &fixture.pr.url,
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        db.update_pr_status(
            &row.key,
            PrqStatus::BlockedCi.as_str(),
            None,
            None,
            Some(&fixture.pr.head_ref_oid),
        )
        .unwrap();
        db.set_pr_agent_attempts(&row.key, 1).unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let sentinel = fixture.dir.path().join("agent-ran");
        let mut config = cfg();
        config.own_prs_only = true;
        config.watch = vec![PrWatchKind::Ci];
        config.agent_command = format!("touch {}", sentinel.display());
        let mut foreign = fixture.proof.clone();
        foreign.viewer.id = "U_someone_else".into();
        let mut forge = fixture.forge(vec![fixture.proof.clone(), fixture.proof.clone(), foreign]);
        forge.pr.status_check_rollup = vec![
            serde_json::from_value(serde_json::json!({"name":"test", "conclusion":"FAILURE"}))
                .unwrap(),
        ];

        // A failed-CI row with an existing attempt bypasses the zero-attempt CI rerun branch at
        // drive_queue's `if kind == PrCiFailure && attempts == 0` check and reaches DispatchAgent.
        let full = uncontained_config();
        let out = drive_queue(
            &config,
            &full,
            &forge,
            fixture.dir.path(),
            db,
            vec![PrItem::from(&row)],
            |_| {},
        );

        let held = db.list_pr_queue().unwrap().remove(0);
        assert!(
            sentinel.exists(),
            "the agent should run before post-agent recheck"
        );
        assert_eq!(
            forge.proof_calls.load(Ordering::SeqCst),
            3,
            "expected acquire, pre-dispatch revalidate, and post-agent proof calls"
        );
        assert_eq!(out.needs_human, vec![7]);
        assert!(
            out.warnings
                .iter()
                .any(|warning| { warning.contains("held after the agent ran") })
        );
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
        assert!(
            held.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("held after the agent ran"))
        );
    }

    #[test]
    fn pre_dispatch_authorship_hold_is_reported_to_progress() {
        use crate::pr_authorship::tests::Fixture;
        use std::sync::atomic::Ordering;

        if crate::agent_run::headless_unsupported().is_some() {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let fixture = Fixture::new();
        let path = fixture.dir.path().to_str().unwrap();
        let db = &fixture.db;
        db.enqueue_bound_pr(
            path,
            7,
            Some(path),
            "fixture",
            "main",
            "github",
            &fixture.pr.url,
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        db.update_pr_status(
            &row.key,
            PrqStatus::BlockedCi.as_str(),
            None,
            None,
            Some(&fixture.pr.head_ref_oid),
        )
        .unwrap();
        // One spent attempt skips the zero-attempt CI rerun branch.
        db.set_pr_agent_attempts(&row.key, 1).unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let sentinel = fixture.dir.path().join("agent-must-not-run");
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Ci];
        config.agent_command = format!("touch {}", sentinel.display());
        config.own_prs_only = true;
        // The first proof admits; the pre-dispatch revalidation sees another viewer.
        let mut foreign = fixture.proof.clone();
        foreign.viewer.id = "U_someone_else".into();
        let mut forge = fixture.forge(vec![fixture.proof.clone(), foreign]);
        forge.pr.status_check_rollup = vec![
            serde_json::from_value(serde_json::json!({"name":"test", "conclusion":"FAILURE"}))
                .unwrap(),
        ];

        let mut steps = Vec::new();
        let out = drive_queue(
            &config,
            &uncontained_config(),
            &forge,
            fixture.dir.path(),
            db,
            vec![PrItem::from(&row)],
            |s| steps.push((s.number, s.status.to_owned(), s.detail.to_owned())),
        );

        assert!(!sentinel.exists());
        assert_eq!(forge.proof_calls.load(Ordering::SeqCst), 2);
        assert!(out.needs_human.is_empty());
        let durable = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(durable.status, PrqStatus::BlockedCi.as_str());
        assert_eq!(durable.agent_attempts, 1);
        assert!(
            steps.iter().any(|(number, status, detail)| *number == 7
                && status == PrqStatus::BlockedCi.as_str()
                && detail.contains("own-PR automation held")),
            "the diagnostic must reach progress without claiming settlement: {steps:?}"
        );
    }

    #[test]
    fn fake_forge_drives_a_green_pr_to_auto_merge() {
        let (_dir, db) = temp_db("prq-auto");
        db.enqueue_bound_pr(
            "/repo",
            7,
            None,
            "feat",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let forge = FakeForge::new(Some(green_pr()));
        let cfg = cfg(); // merge_mode = auto_merge (default)
        let out = drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert!(out.merged.is_empty(), "{out:?}");
        assert_eq!(out.auto_merge_armed, vec![7], "{out:?}");
        let calls = forge.calls();
        assert!(
            !calls.iter().any(|c| c == "whoami"),
            "namespace identity is never an authorization source: {calls:?}"
        );
        assert!(
            calls.iter().any(|c| c.starts_with("pr_status Number(7)")),
            "{calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("merge Number(7)") && c.ends_with("auto=true")),
            "auto-merge is merge_pr with auto=true: {calls:?}"
        );
    }

    #[test]
    fn fake_forge_direct_mode_merges_now() {
        let (_dir, db) = temp_db("prq-direct");
        db.enqueue_bound_pr(
            "/repo",
            7,
            None,
            "feat",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let forge = FakeForge::new(Some(green_pr()));
        let mut cfg = cfg();
        cfg.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let out = drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(out.merged, vec![7], "{out:?}");
        assert!(
            forge
                .calls()
                .iter()
                .any(|c| c.starts_with("merge Number(7)") && c.ends_with("auto=false")),
            "{:?}",
            forge.calls()
        );
    }

    #[test]
    fn forge_mismatch_is_held_before_any_forge_call() {
        let (_dir, db) = temp_db("prq-forge-mismatch");
        db.enqueue_pr("/repo", 7, Some("/w/feat"), "feat", "main", "gitlab")
            .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let forge = FakeForge::new(Some(green_pr()));
        let mut cfg = cfg();
        cfg.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let mut steps = Vec::new();
        let out = drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |step| steps.push(step.status.to_string()),
        );
        let row = db.list_pr_queue().unwrap().remove(0);
        assert!(forge.calls().is_empty());
        assert_eq!(out.needs_human, vec![7]);
        assert!(steps.contains(&PrqStatus::NeedsHuman.as_str().to_string()));
        assert_eq!(row.status, PrqStatus::NeedsHuman.as_str());
        assert_eq!(row.agent_attempts, 0);
        let detail = row.detail.unwrap();
        assert!(
            detail.contains("gitlab") && detail.contains("github"),
            "{detail}"
        );
        assert!(detail.contains("re-add"), "{detail}");
    }

    #[test]
    fn successful_ci_rerun_is_bounded_across_database_reopen_then_dispatches() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        git_repo_on_branch(&checkout, "feat");
        let checkout = checkout.canonicalize().unwrap();
        let checkout_s = checkout.to_string_lossy().into_owned();
        let path = dir.path().join("pr-rerun.db");
        let mut cfg = cfg();
        cfg.watch = vec![PrWatchKind::Ci];
        cfg.agent_command = "true {prompt}".into();
        cfg.own_prs_only = false;
        let forge = FakeForge::new(Some(failing_ci_pr("abc"))).with_rerun_count(1);
        {
            let db = Db::open_at(&path).unwrap();
            db.enqueue_bound_pr(
                "/repo",
                7,
                Some(&checkout_s),
                "feat",
                "main",
                "github",
                "https://github.com/me/repo/pull/7",
            )
            .unwrap();
            let out = drive_queue(
                &cfg,
                &uncontained_config(),
                &forge,
                Path::new("/repo"),
                &db,
                vec![PrItem::from(&db.list_pr_queue().unwrap()[0])],
                |_| {},
            );
            assert_eq!(
                out.blocked,
                vec![7],
                "the successful rerun gets a fresh CI pass"
            );
            assert_eq!(
                forge
                    .calls()
                    .iter()
                    .filter(|call| call.starts_with("rerun"))
                    .count(),
                1
            );

            let mut pending = failing_ci_pr("abc");
            pending.status_check_rollup[0].status = "IN_PROGRESS".into();
            pending.status_check_rollup[0].conclusion = None;
            *forge.pr.lock().unwrap() = Some(pending);
            let row = db.list_pr_queue().unwrap().remove(0);
            let out = drive_queue(
                &cfg,
                &uncontained_config(),
                &forge,
                Path::new("/repo"),
                &db,
                vec![PrItem::from(&row)],
                |_| {},
            );
            assert_eq!(
                out.blocked,
                vec![7],
                "in-flight CI remains blocked while the rerun is pending"
            );
            assert!(out.needs_human.is_empty());
            assert_eq!(db.list_pr_queue().unwrap()[0].agent_attempts, 0);
            assert_eq!(
                forge
                    .calls()
                    .iter()
                    .filter(|call| call.starts_with("rerun"))
                    .count(),
                1,
                "in-flight checks wait without spending another rerun or agent attempt"
            );

            *forge.pr.lock().unwrap() = Some(failing_ci_pr("abc"));
        }

        let db = Db::open_at(&path).unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(row.ci_rerun_head.as_deref(), Some("abc"));
        let out = drive_queue(
            &cfg,
            &uncontained_config(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert!(out.blocked.is_empty());
        assert_eq!(
            forge
                .calls()
                .iter()
                .filter(|call| call.starts_with("rerun"))
                .count(),
            1,
            "reopening and repeated deterministic failure cannot repeat the mutation"
        );
        assert_eq!(db.list_pr_queue().unwrap()[0].agent_attempts, 1);
    }

    #[test]
    fn ambiguous_rerun_response_keeps_allowance_spent() {
        let (dir, db) = temp_db("prq-rerun-ambiguous");
        let mut cfg = cfg();
        cfg.watch = vec![PrWatchKind::Ci];
        cfg.pause_on_foreign_push = false;
        cfg.agent_command = "true {prompt}".into();
        cfg.own_prs_only = false;
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let forge = FakeForge::new(Some(failing_ci_pr("abc"))).with_rerun_error();
        let out = drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![row.clone()],
            |_| {},
        );
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("ambiguous"))
        );
        assert_eq!(
            db.list_pr_queue().unwrap()[0].ci_rerun_head.as_deref(),
            Some("abc")
        );
        assert_eq!(
            forge
                .calls()
                .iter()
                .filter(|call| call.starts_with("rerun"))
                .count(),
            1
        );
    }

    #[test]
    fn a_new_pr_head_rearms_the_ci_rerun_allowance() {
        let (dir, db) = temp_db("prq-rerun-head-change");
        let mut cfg = cfg();
        cfg.watch = vec![PrWatchKind::Ci];
        cfg.pause_on_foreign_push = false;
        cfg.agent_command = "true {prompt}".into();
        cfg.own_prs_only = false;
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let forge = FakeForge::new(Some(failing_ci_pr("abc"))).with_rerun_count(1);
        drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![row.clone()],
            |_| {},
        );
        *forge.pr.lock().unwrap() = Some(failing_ci_pr("def"));
        let row = db.list_pr_queue().unwrap().remove(0);
        drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(
            forge
                .calls()
                .iter()
                .filter(|call| call.starts_with("rerun"))
                .count(),
            2
        );
        assert_eq!(
            db.list_pr_queue().unwrap()[0].ci_rerun_head.as_deref(),
            Some("def")
        );
    }

    #[test]
    fn concurrent_drivers_can_only_reserve_one_rerun_for_a_head() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pr-rerun-race.db");
        let db = Db::open_at(&path).unwrap();
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        drop(db);

        let forge =
            std::sync::Arc::new(FakeForge::new(Some(failing_ci_pr("abc"))).with_rerun_count(1));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let path = path.clone();
                let forge = forge.clone();
                let barrier = barrier.clone();
                let row = row.clone();
                let checkout = checkout.clone();
                std::thread::spawn(move || {
                    let db = Db::open_at(&path).unwrap();
                    let mut cfg = cfg();
                    cfg.watch = vec![PrWatchKind::Ci];
                    cfg.agent_command = "true {prompt}".into();
                    cfg.own_prs_only = false;
                    barrier.wait();
                    drive_queue(
                        &cfg,
                        &Config::default(),
                        forge.as_ref(),
                        &checkout,
                        &db,
                        vec![row.clone()],
                        |_| {},
                    );
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(
            forge
                .calls()
                .iter()
                .filter(|call| call.starts_with("rerun"))
                .count(),
            1,
            "driver workers racing the same persisted head share one reservation"
        );
    }

    #[test]
    fn fake_forge_fetch_failure_is_a_warning_not_a_verdict() {
        let (dir, db) = temp_db("prq-gone");
        let forge = FakeForge::new(None); // every fetch → NoPr
        let out = drive_queue(
            &cfg(),
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![saved_bound_item(&dir, &db, item())],
            |_| {},
        );
        assert!(out.merged.is_empty());
        assert!(
            !forge.calls().iter().any(|c| c.starts_with("merge")),
            "never merges what it could not fetch: {:?}",
            forge.calls()
        );
    }

    #[test]
    fn fetch_failure_never_writes_status() {
        let (dir, db) = temp_db("prq-hold");
        let saved = saved_bound_item(
            &dir,
            &db,
            PrItem {
                key: String::new(),
                number: 8754,
                pr_url: Some("https://github.com/me/repo/pull/8754".into()),
                ..item()
            },
        );
        db.update_pr_status(
            &saved.key,
            PrqStatus::NeedsHuman.as_str(),
            Some("ci"),
            Some("held by a human"),
            None,
        )
        .unwrap();

        let conn = rusqlite::Connection::open(dir.path().join("prq-hold.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE status_writes(n INTEGER);
             CREATE TRIGGER count_status_writes AFTER UPDATE OF status ON pr_queue
             BEGIN INSERT INTO status_writes VALUES (1); END;",
        )
        .unwrap();

        drive_queue(
            &cfg(),
            &Config::default(),
            &FakeForge::new(None),
            Path::new("/repo"),
            &db,
            vec![saved.clone()],
            |_| {},
        );

        let status_writes = conn
            .query_row("SELECT COUNT(*) FROM status_writes", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(
            status_writes, 0,
            "fetch failure must not issue UPDATE OF status"
        );
        let row = db
            .list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.key == saved.key)
            .unwrap();
        assert_eq!(row.status, PrqStatus::NeedsHuman.as_str());
        assert!(row.detail.as_deref().unwrap().starts_with("PR #8754: "));
    }

    #[test]
    fn explicit_review_watch_is_required_for_deep_fetch() {
        let (dir, db) = temp_db("prq-review-filter");
        let forge = FakeForge::new(Some(requested_pr()))
            .with_conversation(review_conversation("rename this"));
        let mut cfg = cfg();
        cfg.watch = vec![PrWatchKind::Ci];
        drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![saved_bound_item(&dir, &db, item())],
            |_| {},
        );
        assert!(
            !forge.calls().iter().any(|call| call == "conversation"),
            "unwatched review data must not be fetched: {:?}",
            forge.calls()
        );
        assert!(db.list_review_tasks().unwrap().is_empty());
    }

    #[test]
    fn per_thread_task_suppresses_the_generic_review_agent() {
        let (dir, db) = temp_db("prq-review-dedupe");
        let forge = FakeForge::new(Some(requested_pr()))
            .with_conversation(review_conversation("rename this"));
        let mut cfg = cfg();
        cfg.agent_command = "true {prompt}".into();
        let mut statuses = Vec::new();
        let out = drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![saved_bound_item(&dir, &db, item())],
            |step| statuses.push(step.status.to_string()),
        );
        assert_eq!(db.list_review_tasks().unwrap().len(), 1);
        assert_eq!(out.review_events.len(), 1);
        assert_eq!(statuses, vec![PrqStatus::BlockedReview.as_str()]);
        assert!(
            !statuses.contains(&PrqStatus::AgentRunning.as_str().to_string()),
            "aggregate PrReview must not launch beside a thread task"
        );

        let unchanged = drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![saved_bound_item(&dir, &db, item())],
            |_| {},
        );
        assert!(unchanged.review_events.is_empty());

        let revised_forge = FakeForge::new(Some(requested_pr()))
            .with_conversation(review_conversation("a newer comment"));
        let revised = drive_queue(
            &cfg,
            &Config::default(),
            &revised_forge,
            Path::new("/repo"),
            &db,
            vec![saved_bound_item(&dir, &db, item())],
            |_| {},
        );
        assert_eq!(revised.review_events.len(), 1);
    }

    #[test]
    fn by_number_review_task_keeps_missing_worktree_human_only() {
        let (dir, db) = temp_db("prq-review-by-number");
        let forge = FakeForge::new(Some(requested_pr()))
            .with_conversation(review_conversation("rename this"));
        let mut cfg = cfg();
        cfg.agent_command = "true {prompt}".into();
        let mut number_only = item();
        number_only.worktree = None;
        let mut statuses = Vec::new();
        let out = drive_queue(
            &cfg,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![saved_bound_item(&dir, &db, number_only)],
            |step| statuses.push(step.status.to_string()),
        );
        let task = db.list_review_tasks().unwrap().pop().unwrap();
        assert!(task.worktree_path.is_empty());
        assert_eq!(out.review_events.len(), 1);
        assert_eq!(out.review_events[0].0.worktree_path, "");
        assert!(!statuses.contains(&PrqStatus::AgentRunning.as_str().to_string()));
    }

    #[test]
    fn transient_review_failure_keeps_the_durable_task_stale() {
        let (dir, db) = temp_db("prq-review-stale");
        let first = FakeForge::new(Some(requested_pr()))
            .with_conversation(review_conversation("first revision"));
        drive_queue(
            &cfg(),
            &Config::default(),
            &first,
            Path::new("/repo"),
            &db,
            vec![saved_bound_item(&dir, &db, item())],
            |_| {},
        );
        let before = db.list_review_tasks().unwrap();
        assert_eq!(before.len(), 1);

        let failed = FakeForge::new(Some(requested_pr())).fail_conversation();
        let out = drive_queue(
            &cfg(),
            &Config::default(),
            &failed,
            Path::new("/repo"),
            &db,
            vec![saved_bound_item(&dir, &db, item())],
            |_| {},
        );
        assert_eq!(db.list_review_tasks().unwrap(), before);
        assert!(out.warnings.iter().any(|warning| warning.contains("stale")));
    }

    #[test]
    fn unsupported_platform_holds_pr_before_rerun_reservation_or_agent_attempt() {
        let (dir, db) = temp_db("prq-unsupported-platform");
        let sentinel = dir.path().join("agent-was-run");
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Ci];
        config.own_prs_only = false;
        config.agent_command = format!("touch {}", sentinel.display());
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let forge = FakeForge::new(Some(failing_ci_pr("abc"))).with_rerun_count(1);
        let unsupported = crate::agent_run::force_headless_unsupported();
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![row.clone()],
            |_| {},
        );
        drop(unsupported);

        assert_eq!(out.blocked, vec![7]);
        assert_eq!(out.unsupported_headless_platform, vec![7]);
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("unsupported_headless_platform"))
        );
        assert!(!forge.calls().iter().any(|call| call.starts_with("rerun")));
        let row = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(row.ci_rerun_head, None);
        assert_eq!(row.agent_attempts, 0);
        assert_eq!(row.status, "blocked_ci");
        assert!(!sentinel.exists());
        assert_eq!(
            row.headless_hold_code(),
            Some(thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform)
        );
        assert!(
            row.headless_hold_reason()
                .unwrap()
                .contains("unsupported on this headless platform")
        );
        assert_eq!(
            serde_json::to_value(&row).unwrap()["headless_hold_code"],
            "unsupported_headless_platform"
        );
    }

    #[test]
    fn unsupported_platform_holds_pr_conflict_with_typed_code_without_spending_attempt() {
        let (dir, db) = temp_db("prq-unsupported-conflict");
        let sentinel = dir.path().join("agent-was-run");
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Conflict];
        config.own_prs_only = false;
        config.agent_command = format!("touch {}", sentinel.display());
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 8, "feat", "https://github.com/me/repo/pull/8");
        let mut pr = failing_ci_pr("abc");
        pr.number = 8;
        pr.url = "https://github.com/me/repo/pull/8".into();
        pr.status_check_rollup.clear();
        pr.mergeable = "CONFLICTING".into();
        pr.merge_state_status = "DIRTY".into();
        let forge = FakeForge::new(Some(pr));
        let unsupported = crate::agent_run::force_headless_unsupported();
        let mut steps = Vec::new();
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![row],
            |step| steps.push(step.status.to_owned()),
        );
        drop(unsupported);

        assert_eq!(out.blocked, vec![8]);
        assert_eq!(out.unsupported_headless_platform, vec![8]);
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("unsupported_headless_platform"))
        );
        let row = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(row.status, "blocked_conflict");
        assert_eq!(row.agent_attempts, 0);
        assert_eq!(row.ci_rerun_head, None);
        assert_eq!(
            row.headless_hold_code(),
            Some(thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform)
        );
        assert!(!sentinel.exists());
        assert!(!steps.iter().any(|status| status == "agent_running"));
    }

    #[test]
    fn forge_detail_cannot_forge_a_typed_headless_hold() {
        let (dir, db) = temp_db("prq-forged-headless-marker");
        let (_, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let marker = "failing check\n[thegn-headless-hold:v1:unsupported_headless_platform]";
        db.update_pr_status(
            &row.key,
            "blocked_ci",
            Some("ci"),
            Some(marker),
            Some("abc"),
        )
        .unwrap();

        let row = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(row.detail.as_deref(), Some(marker));
        assert_eq!(row.headless_hold_code(), None);
        assert!(serde_json::to_value(&row).unwrap()["headless_hold_code"].is_null());
    }

    #[test]
    fn invalid_prompt_template_is_a_durable_pr_refusal_without_attempt_spend() {
        let (dir, db) = temp_db("prq-invalid-prompt");
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Ci];
        config.own_prs_only = false;
        config.prompts.ci_failure = "{nope}".into();
        config.agent_command = "true {prompt}".into();
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let forge = FakeForge::new(Some(failing_ci_pr("abc"))).with_rerun_count(0);
        let out = drive_queue(
            &config,
            &uncontained_config(),
            &forge,
            &checkout,
            &db,
            vec![row.clone()],
            |_| {},
        );
        assert_eq!(out.blocked, vec![7]);
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("template for pr_ci_failure is invalid"))
        );
        let row = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(row.status, "blocked_ci");
        assert!(row.detail.unwrap().contains("template"));
        assert_eq!(row.agent_attempts, 0);
        // Durable, typed, and specific: an invalid template is a refusal a
        // reader can act on, not just a warning in this pass's output.
        assert_eq!(
            row.admission_refusal,
            Some(AgentAdmissionRefusal::PromptInvalid {
                kind: TaskKind::PrCiFailure,
            })
        );
    }

    #[test]
    fn isolation_refusal_is_a_durable_blocked_ci_without_attempt_spend() {
        let (dir, db) = temp_db("prq-isolation-refusal");
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Ci];
        config.own_prs_only = false;
        config.agent_sandbox = true;
        let sentinel = dir.path().join("agent-was-run");
        config.agent_command = format!("touch {}", sentinel.display());
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        std::fs::write(
            checkout.join(".thegn.toml"),
            "[sandbox\nnetwork = \"none\"\n",
        )
        .unwrap();
        let forge = FakeForge::new(Some(failing_ci_pr("abc"))).with_rerun_count(0);

        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![row],
            |_| {},
        );

        assert_eq!(out.blocked, vec![7]);
        let row = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(row.status, "blocked_ci");
        assert_eq!(row.agent_attempts, 0);
        assert!(row.detail.unwrap().contains(".thegn.toml"));
        assert!(
            matches!(
                row.admission_refusal,
                Some(AgentAdmissionRefusal::IsolationRefused(_))
            ),
            "refusal={:?}",
            row.admission_refusal
        );
        assert!(!sentinel.exists());
    }

    #[test]
    fn identity_change_between_read_and_merge_holds_without_merge() {
        let (_dir, db) = temp_db("prq-read-effect-identity");
        db.enqueue_bound_pr(
            "/repo",
            7,
            None,
            "feature",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let mut changed = green_pr();
        changed.url = "https://github.com/other/repo/pull/7".into();
        let forge =
            FakeForge::new(Some(green_pr())).with_status_sequence(vec![green_pr(), changed]);
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert!(out.needs_human.contains(&7));
        assert!(!forge.calls().iter().any(|call| call.starts_with("merge")));
    }

    #[test]
    fn moved_head_between_read_and_rerun_spends_no_allowance() {
        let (dir, db) = temp_db("prq-read-effect-head");
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let original = failing_ci_pr("head-a");
        let mut moved = original.clone();
        moved.head_ref_oid = "head-b".into();
        let forge =
            FakeForge::new(Some(original.clone())).with_status_sequence(vec![original, moved]);
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Ci];
        config.own_prs_only = false;
        config.agent_command = "true {prompt}".into();
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![row.clone()],
            |_| {},
        );
        assert!(out.blocked.contains(&7));
        assert!(!forge.calls().iter().any(|call| call.starts_with("rerun")));
        let current = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(current.ci_rerun_head, None);
        assert_eq!(current.agent_attempts, 0);
    }

    #[test]
    fn foreign_push_during_wait_persists_budget_refill_for_later_ci_failure() {
        let (dir, db) = temp_db("prq-wait-push-budget");
        let (checkout, initial_row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let key = initial_row.key;
        db.set_pr_agent_attempts(&key, 3).unwrap();
        db.update_pr_status(&key, "blocked_ci", Some("ci"), None, Some("head-a"))
            .unwrap();
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Ci];
        config.own_prs_only = false;
        config.pause_on_foreign_push = false;
        config.agent_command = "true {prompt}".into();
        let mut pending = failing_ci_pr("head-b");
        pending.status_check_rollup[0].status = "IN_PROGRESS".into();
        pending.status_check_rollup[0].conclusion = None;
        let forge = FakeForge::new(Some(pending)).with_rerun_count(1);
        let row = db.list_pr_queue().unwrap().remove(0);
        drive_queue(
            &config,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(
            db.list_pr_queue().unwrap()[0].agent_attempts,
            0,
            "Wait persists the foreign-push refill"
        );
        *forge.pr.lock().unwrap() = Some(failing_ci_pr("head-b"));
        let row = db.list_pr_queue().unwrap().remove(0);
        drive_queue(
            &config,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(
            forge
                .calls()
                .iter()
                .filter(|call| call.starts_with("rerun"))
                .count(),
            1,
            "the later CI failure dispatches the rerun using the refilled budget"
        );
    }

    #[test]
    fn push_budget_matrix_never_refills_an_own_head_and_holds_only_on_a_foreign_push() {
        for (pause_on_foreign_push, reset_attempts_on_push, own_head) in [
            (true, true, true),
            (true, true, false),
            (true, false, true),
            (true, false, false),
            (false, true, true),
            (false, true, false),
            (false, false, true),
            (false, false, false),
        ] {
            let cell = format!(
                "pause={pause_on_foreign_push}, reset={reset_attempts_on_push}, head={}",
                if own_head { "own" } else { "foreign" }
            );
            let (dir, db) = temp_db("prq-push-budget-matrix");
            let (checkout, initial_row) =
                enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
            let key = initial_row.key;
            db.set_pr_agent_attempts(&key, 2).unwrap();
            let previous_head = if own_head { "head-b" } else { "head-a" };
            db.update_pr_status(&key, "blocked_ci", Some("ci"), None, Some(previous_head))
                .unwrap();

            let mut config = cfg();
            config.watch = vec![PrWatchKind::Ci];
            config.own_prs_only = false;
            config.agent_command = "true {prompt}".into();
            config.agent_max_attempts = 5;
            config.pause_on_foreign_push = pause_on_foreign_push;
            config.reset_attempts_on_push = reset_attempts_on_push;
            let forge = FakeForge::new(Some(failing_ci_pr("head-b"))).with_rerun_count(1);
            let row = db.list_pr_queue().unwrap().remove(0);
            // The default isolation floor holds the dispatch before an agent can run;
            // these non-held cells prove the queue's resulting status under that floor.
            drive_queue(
                &config,
                &Config::default(),
                &forge,
                &checkout,
                &db,
                vec![PrItem::from(&row)],
                |_| {},
            );

            let current = db.list_pr_queue().unwrap().remove(0);
            let detail = current.detail.as_deref().unwrap_or("");
            if own_head || !pause_on_foreign_push {
                assert_eq!(
                    current.status,
                    PrqStatus::BlockedCi.as_str(),
                    "{cell}: the default isolation floor holds the CI dispatch"
                );
            }
            if own_head {
                assert!(
                    current.agent_attempts >= 2,
                    "{cell}: an already-recorded own head must not refill the attempt budget"
                );
                assert!(
                    current.status != PrqStatus::NeedsHuman.as_str()
                        || !detail.contains("someone else pushed"),
                    "{cell}: an own head must not trigger the foreign-push hold"
                );
            } else if pause_on_foreign_push {
                assert_eq!(
                    current.status,
                    PrqStatus::NeedsHuman.as_str(),
                    "{cell}: a foreign head with pause enabled must be held"
                );
                assert!(
                    detail.contains("someone else pushed"),
                    "{cell}: the hold must explain the foreign push"
                );
                assert_eq!(
                    current.agent_attempts, 2,
                    "{cell}: pausing on a foreign push must preserve the attempt budget"
                );
                assert!(
                    !forge.calls().iter().any(|call| call.starts_with("rerun")),
                    "{cell}: a held foreign head must not spend a CI rerun"
                );
            } else if reset_attempts_on_push {
                assert_eq!(
                    current.agent_attempts, 0,
                    "{cell}: a foreign head with pause disabled and reset enabled must refill the budget"
                );
            } else {
                assert_eq!(
                    current.agent_attempts, 2,
                    "{cell}: reset disabled must keep the persisted attempt budget"
                );
            }
        }
    }

    #[test]
    fn rebind_between_read_and_dispatch_holds_without_agent() {
        let (dir, db) = temp_db("prq-rebind-before-dispatch");
        let checkout = dir.path().join("checkout");
        std::fs::create_dir(&checkout).unwrap();
        git_repo_on_branch(&checkout, "feat");
        let checkout = checkout.canonicalize().unwrap();
        let checkout = checkout.to_string_lossy().into_owned();
        let sentinel = dir.path().join("agent-ran");
        db.enqueue_bound_pr(
            "/repo",
            7,
            Some(&checkout),
            "feat",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .unwrap();
        let stale = PrItem::from(&db.list_pr_queue().unwrap()[0]);
        db.rebind_pr(
            &stale.key,
            &thegn_core::db::PrRebind {
                worktree: Some(checkout),
                branch: "feat".into(),
                base_branch: "main".into(),
                forge: "github".into(),
                pr_url: "https://github.com/me/repo/pull/7".into(),
            },
        )
        .unwrap();
        let mut config = cfg();
        config.watch = vec![PrWatchKind::Ci];
        config.agent_command = format!("touch {}", sentinel.display());
        config.own_prs_only = false;
        let forge = FakeForge::new(Some(failing_ci_pr("abc")));
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![stale],
            |_| {},
        );
        assert!(out.needs_human.contains(&7));
        assert_eq!(db.list_pr_queue().unwrap()[0].agent_attempts, 0);
        assert!(!sentinel.exists());
        assert!(!forge.calls().iter().any(|call| call.starts_with("rerun")));
    }

    #[test]
    fn same_number_other_project_never_reaches_effects() {
        let (_dir, db) = temp_db("prq-same-number-other-project");
        db.enqueue_bound_pr(
            "/repo",
            7,
            None,
            "feature",
            "main",
            "github",
            "https://github.com/other/project/pull/7",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let mut originally_bound = green_pr();
        originally_bound.url = "https://github.com/other/project/pull/7".into();
        let forge = FakeForge::new(Some(green_pr()))
            .with_status_sequence(vec![originally_bound, green_pr()]);
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert!(out.needs_human.contains(&7));
        assert!(
            forge
                .calls()
                .iter()
                .all(|call| !call.starts_with("merge") && !call.starts_with("rerun"))
        );
        assert_eq!(db.list_pr_queue().unwrap()[0].agent_attempts, 0);
    }

    #[test]
    fn remote_checkout_identity_uses_remote_git_paths_without_local_canonicalization() {
        let remote = GitLoc::Provider {
            control_prefix: vec!["fixture-provider".into()],
            path: "/workspace/project".into(),
        };
        assert_eq!(
            checkout_root_matches(&remote, " /workspace/project\n", "/workspace/project"),
            Some(true)
        );
        assert_eq!(
            checkout_root_matches(&remote, "/workspace/other", "/workspace/project"),
            Some(false)
        );
    }

    #[test]
    fn classify_checkout_read_separates_git_refusal_from_unreadable() {
        use thegn_core::git_run::{GitOutcome, GitTextError};

        assert_eq!(
            classify_checkout_read(Ok("main".into()), false),
            CheckoutRead::Value("main".into())
        );
        assert!(matches!(
            classify_checkout_read(Ok(String::new()), false),
            CheckoutRead::Unreadable(_)
        ));
        assert_eq!(
            classify_checkout_read(
                Err(GitTextError::Failed(GitOutcome::Exit {
                    code: Some(128),
                    stderr_tail: "fatal: not a git repository".into(),
                })),
                false,
            ),
            CheckoutRead::Missing
        );
        assert!(matches!(
            classify_checkout_read(
                Err(GitTextError::Failed(GitOutcome::Spawn(
                    std::io::Error::from(std::io::ErrorKind::NotFound,)
                ))),
                false,
            ),
            CheckoutRead::Unreadable(_)
        ));
        assert!(matches!(
            classify_checkout_read(
                Err(GitTextError::Failed(GitOutcome::Spawn(
                    std::io::Error::from(std::io::ErrorKind::PermissionDenied,)
                ))),
                false,
            ),
            CheckoutRead::Unreadable(_)
        ));
        assert!(matches!(
            classify_checkout_read(Err(GitTextError::Failed(GitOutcome::Timeout)), false,),
            CheckoutRead::Unreadable(_)
        ));
        assert!(matches!(
            classify_checkout_read(Err(GitTextError::InvalidUtf8), false),
            CheckoutRead::Unreadable(_)
        ));
    }

    #[test]
    fn classify_checkout_read_treats_remote_255_as_unreadable() {
        use thegn_core::git_run::{GitOutcome, GitTextError};

        let remote_255 = || -> Result<String, GitTextError> {
            Err(GitTextError::Failed(GitOutcome::Exit {
                code: Some(255),
                stderr_tail: "ssh: connect to host x port 22: No route".into(),
            }))
        };
        assert!(matches!(
            classify_checkout_read(remote_255(), true),
            CheckoutRead::Unreadable(_)
        ));
        assert_eq!(
            classify_checkout_read(remote_255(), false),
            CheckoutRead::Missing
        );

        for remote in [false, true] {
            assert_eq!(
                classify_checkout_read(
                    Err(GitTextError::Failed(GitOutcome::Exit {
                        code: Some(128),
                        stderr_tail: "fatal: not a git repository".into(),
                    })),
                    remote,
                ),
                CheckoutRead::Missing
            );
        }
    }

    #[test]
    fn classify_checkout_read_flattens_and_bounds_the_reason() {
        use thegn_core::git_run::{GitOutcome, GitTextError};

        let mut stderr_tail = "a\nb\n".to_owned();
        stderr_tail.push_str(&"x".repeat(500));
        let read = classify_checkout_read(
            Err(GitTextError::Failed(GitOutcome::Exit {
                code: Some(255),
                stderr_tail,
            })),
            true,
        );
        assert!(matches!(
            read,
            CheckoutRead::Unreadable(why) if !why.contains('\n') && why.chars().count() <= 200
        ));
    }

    #[test]
    fn read_checkout_reads_a_real_repository_and_reports_a_plain_directory_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        git_repo_on_branch(dir.path(), "feat");
        let checkout = GitLoc::from_db(dir.path().to_str().unwrap(), None);
        assert_eq!(
            read_checkout(&checkout, &["rev-parse", "--abbrev-ref", "HEAD"]),
            CheckoutRead::Value("feat".into())
        );

        let not_a_directory = dir.path().join("tracked");
        let file_checkout = GitLoc::from_db(not_a_directory.to_str().unwrap(), None);
        // `git -C <file>` refuses the path with exit 128; Git runs from the caller's cwd,
        // so the OS does not report a spawn failure for this path.
        assert!(matches!(
            read_checkout(&file_checkout, &["rev-parse", "--abbrev-ref", "HEAD"]),
            CheckoutRead::Missing
        ));

        let plain_dir = tempfile::tempdir().unwrap();
        let plain_checkout = GitLoc::from_db(plain_dir.path().to_str().unwrap(), None);
        assert_eq!(
            read_checkout(&plain_checkout, &["rev-parse", "--abbrev-ref", "HEAD"]),
            CheckoutRead::Missing
        );

        let gone = dir.path().join("gone");
        let missing_checkout = GitLoc::from_db(gone.to_str().unwrap(), None);
        assert_eq!(
            read_checkout(&missing_checkout, &["rev-parse", "--abbrev-ref", "HEAD"]),
            CheckoutRead::Missing
        );
    }

    #[test]
    fn branch_hold_actual_names_an_unreadable_branch() {
        assert_eq!(
            branch_hold_actual(&CheckoutRead::Value("feat".into())),
            "feat"
        );
        assert_eq!(branch_hold_actual(&CheckoutRead::Missing), "unknown");
        assert_eq!(
            branch_hold_actual(&CheckoutRead::Unreadable("timed out".into())),
            "unknown (could not be read: timed out)"
        );
    }

    #[test]
    fn direct_merge_passes_the_reviewed_head() {
        let (dir, db) = temp_db("prq-reviewed-head");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr()));
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(out.merged, vec![7]);
        assert!(forge.calls().iter().any(|call| {
            call.starts_with("merge Number(7)") && call.contains("head=Some(\"abc\")")
        }));
    }

    #[test]
    fn direct_merge_rechecks_approval_before_requesting_merge() {
        let (dir, db) = temp_db("prq-review-dismissed-before-merge");
        let row = enqueue_merge_test_row(&dir, &db);
        let mut approval_dismissed = green_pr();
        approval_dismissed.review_decision = None;
        let forge = FakeForge::new(Some(green_pr()))
            .with_status_sequence(vec![green_pr(), approval_dismissed]);
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;

        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );

        assert!(out.merged.is_empty());
        assert!(out.merge_requested.is_empty());
        assert_eq!(out.blocked, vec![7]);
        assert!(
            !forge
                .calls()
                .iter()
                .any(|call| call.starts_with("merge Number(7)"))
        );
        let persisted = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(persisted.status, PrqStatus::BlockedReview.as_str());
        assert_eq!(persisted.blocker.as_deref(), Some("awaiting_review"));
        assert_eq!(
            persisted.detail.as_deref(),
            Some("merge held: awaiting_review")
        );
    }

    #[test]
    fn direct_merge_without_confirmation_is_requested_not_merged() {
        let (dir, db) = temp_db("prq-merge-requested");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr())).without_direct_confirmation();
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let mut steps = Vec::new();
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |step| steps.push(step.status.to_owned()),
        );
        assert!(out.merged.is_empty());
        assert_eq!(out.merge_requested, vec![7]);
        assert!(steps.contains(&PrqStatus::Merging.as_str().to_owned()));
    }

    #[test]
    fn pr_closed_during_merge_request_is_recorded_closed_not_ready_or_requested() {
        for merge_mode in [
            thegn_core::config::PrMergeMode::Thegn,
            thegn_core::config::PrMergeMode::AutoMerge,
        ] {
            let (dir, db) = temp_db("prq-merge-closed");
            let row = enqueue_merge_test_row(&dir, &db);
            let forge = FakeForge::new(Some(green_pr())).closing_on_merge();
            let mut config = cfg();
            config.merge_mode = merge_mode;
            let mut steps = Vec::new();
            let out = drive_queue(
                &config,
                &Config::default(),
                &forge,
                Path::new("/repo"),
                &db,
                vec![PrItem::from(&row)],
                |step| steps.push(step.status.to_owned()),
            );
            assert!(out.merged.is_empty(), "{merge_mode:?}: {out:?}");
            assert!(out.merge_requested.is_empty(), "{merge_mode:?}: {out:?}");
            assert!(out.auto_merge_armed.is_empty(), "{merge_mode:?}: {out:?}");
            assert!(out.needs_human.is_empty(), "{merge_mode:?}: {out:?}");
            assert_eq!(out.dropped, vec![7], "{merge_mode:?}: {out:?}");
            assert_eq!(
                steps.last().map(String::as_str),
                Some(PrqStatus::Closed.as_str())
            );
            let persisted = db.list_pr_queue().unwrap().remove(0);
            assert_eq!(
                persisted.status,
                PrqStatus::Closed.as_str(),
                "{merge_mode:?}"
            );
            assert_eq!(
                persisted.detail.as_deref(),
                Some("closed on the forge without merging")
            );
        }
    }

    #[test]
    fn a_row_held_needs_human_after_load_is_not_merged() {
        let (dir, db) = temp_db("prq-merge-held-mid-pass");
        let row = enqueue_merge_test_row(&dir, &db);
        let item = PrItem::from(&row);
        // Another dispatcher holds the row after this pass loaded it.
        db.update_pr_status(
            &row.key,
            PrqStatus::NeedsHuman.as_str(),
            None,
            Some("two active rows on one worktree"),
            None,
        )
        .unwrap();
        let forge = FakeForge::new(Some(green_pr()));
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![item],
            |_| {},
        );
        assert!(
            !forge.calls().iter().any(|call| call.starts_with("merge ")),
            "{:?}",
            forge.calls()
        );
        assert!(out.merged.is_empty(), "{out:?}");
        assert_eq!(out.needs_human, vec![7], "{out:?}");
        let persisted = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(persisted.status, PrqStatus::NeedsHuman.as_str());
        assert!(
            persisted
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("two active rows on one worktree")),
            "{persisted:?}"
        );
    }

    #[test]
    fn concurrent_hold_wins_when_forge_head_moves_during_reattestation() {
        let (dir, db) = temp_db("prq-hold-and-head-move");
        let row = enqueue_merge_test_row(&dir, &db);
        let item = PrItem::from(&row);
        let mut moved = green_pr();
        moved.head_ref_oid = "new-head".into();
        let row_db = db.list_pr_queue().unwrap().remove(0);
        let hold_db = dir.path().join("prq-hold-and-head-move.db");
        let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = call_count.clone();
        let hook = std::sync::Arc::new(move || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                let writer = Db::open_at(&hold_db).unwrap();
                writer
                    .update_pr_status(
                        &row_db.key,
                        PrqStatus::NeedsHuman.as_str(),
                        None,
                        Some("concurrent identity hold"),
                        None,
                    )
                    .unwrap();
            }
        });
        let forge = FakeForge::new(Some(green_pr()))
            .with_status_sequence(vec![green_pr(), moved])
            .with_status_hook(hook);
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![item],
            |_| {},
        );

        assert!(!forge.calls().iter().any(|call| call.starts_with("merge ")));
        assert_eq!(out.needs_human, vec![7]);
        let held = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
        assert_eq!(held.detail.as_deref(), Some("concurrent identity hold"));
    }

    #[test]
    fn hold_written_by_merging_progress_callback_blocks_forge_merge() {
        let (dir, db) = temp_db("prq-merge-callback-hold");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr()));
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |step| {
                if step.status == PrqStatus::Merging.as_str() {
                    db.update_pr_status(
                        step.key,
                        PrqStatus::NeedsHuman.as_str(),
                        None,
                        Some("callback hold"),
                        None,
                    )
                    .unwrap();
                }
            },
        );

        assert!(!forge.calls().iter().any(|call| call.starts_with("merge ")));
        assert_eq!(out.needs_human, vec![7]);
        let held = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
        assert_eq!(held.detail.as_deref(), Some("callback hold"));
    }

    #[test]
    fn server_merge_queue_acceptance_is_reported_separately() {
        let (dir, db) = temp_db("prq-server-queue");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr()))
            .without_direct_confirmation()
            .with_server_queue();
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );

        assert_eq!(out.queued, vec![7]);
        assert!(out.merged.is_empty());
        assert!(out.merge_requested.is_empty());
        assert!(out.merge_unknown.is_empty());
        let persisted = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(persisted.status, PrqStatus::Merging.as_str());
        assert!(forge.calls().iter().any(|call| {
            call.starts_with("merge Number(7)") && call.contains("head=Some(\"abc\")")
        }));
    }

    #[test]
    fn stale_head_refusal_is_refresh_required_not_needs_human() {
        let (dir, db) = temp_db("prq-stale-head");
        let row = enqueue_merge_test_row(&dir, &db);
        db.set_pr_agent_attempts(&row.key, 3).unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let forge = FakeForge::new(Some(green_pr()))
            .with_merge_error(ForgeError::Other("head mismatch".into()))
            .with_merge_head_after("new-head");
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let mut steps = Vec::new();
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |step| steps.push(step.status.to_owned()),
        );
        let row_after = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(out.blocked, vec![7]);
        assert!(out.needs_human.is_empty());
        assert_eq!(steps.last().map(String::as_str), Some("watching"));
        assert_eq!(row_after.agent_attempts, 3);
        assert_eq!(row_after.status, PrqStatus::Watching.as_str());
        assert_eq!(row_after.last_head_oid.as_deref(), Some("abc"));
        let observed = forge.pr.lock().unwrap().clone().unwrap();
        assert_eq!(observed.state, "OPEN");
        assert_eq!(observed.head_ref_oid, "new-head");
        assert!(
            forge
                .calls()
                .iter()
                .any(|call| call.contains("head=Some(\"abc\")"))
        );

        let sentinel = dir.path().join("agent-must-not-run-after-foreign-push");
        let mut second_config = cfg();
        second_config.watch = vec![PrWatchKind::Ci];
        second_config.own_prs_only = false;
        second_config.pause_on_foreign_push = true;
        second_config.agent_command = format!("touch {}", sentinel.display());
        second_config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let second_row = db.list_pr_queue().unwrap().remove(0);
        let failing_ci = FakeForge::new(Some(failing_ci_pr("new-head")));
        let second = drive_queue(
            &second_config,
            &Config::default(),
            &failing_ci,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&second_row)],
            |_| {},
        );
        let second_row_after = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(second.needs_human, vec![7]);
        assert_eq!(second_row_after.status, PrqStatus::NeedsHuman.as_str());
        assert!(
            second_row_after
                .detail
                .unwrap()
                .contains("someone else pushed")
        );
        assert!(!sentinel.exists());
        assert!(
            !failing_ci
                .calls()
                .iter()
                .any(|call| call.starts_with("agent"))
        );
    }

    #[test]
    fn ambiguous_network_error_keeps_merging_and_reports_unknown() {
        let (dir, db) = temp_db("prq-merge-unknown");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr())).with_merge_error(ForgeError::Offline);
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let mut steps = Vec::new();
        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |step| steps.push(step.status.to_owned()),
        );
        assert!(out.merged.is_empty());
        assert_eq!(out.merge_unknown, vec![7]);
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("merge outcome unknown"))
        );
        assert_eq!(steps.last().map(String::as_str), Some("merging"));
    }

    #[test]
    fn armed_auto_merge_is_rearmed_each_pass_and_never_counted_merged() {
        let (dir, db) = temp_db("prq-auto-cancelled");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr()));
        let config = cfg();
        let first = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        let second = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&db.list_pr_queue().unwrap()[0])],
            |_| {},
        );
        assert_eq!(first.auto_merge_armed, vec![7]);
        assert_eq!(second.auto_merge_armed, vec![7]);
        assert!(first.merged.is_empty() && second.merged.is_empty());
        assert_eq!(
            forge
                .calls()
                .iter()
                .filter(|call| call.ends_with("auto=true"))
                .count(),
            2
        );
    }

    #[test]
    fn merge_is_held_before_any_mutation_when_the_forge_cannot_fence_the_head() {
        let (dir, db) = temp_db("prq-no-head-fence");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr())).without_expected_head_cap();
        let mut steps = Vec::new();
        let out = drive_queue(
            &cfg(),
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |step| steps.push(step.status.to_owned()),
        );

        assert_eq!(out.needs_human, vec![7]);
        assert!(out.merged.is_empty());
        assert!(out.auto_merge_armed.is_empty());
        assert!(out.merge_requested.is_empty());
        assert!(!forge.calls().iter().any(|call| call.starts_with("merge ")));
        assert!(steps.contains(&PrqStatus::NeedsHuman.as_str().to_owned()));
        assert!(!steps.contains(&PrqStatus::Merging.as_str().to_owned()));
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("cannot fence a merge"))
        );
        let persisted = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(persisted.status, PrqStatus::NeedsHuman.as_str());
        assert_eq!(
            persisted.detail.as_deref(),
            Some(
                "this forge cannot fence a merge to the reviewed head (`merge_expected_head`); merge it yourself or enable a forge that can"
            )
        );
    }

    #[test]
    fn merge_proceeds_when_the_forge_advertises_head_fencing() {
        let (dir, db) = temp_db("prq-head-fence-supported");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr()));
        let out = drive_queue(
            &cfg(),
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );

        assert_eq!(out.auto_merge_armed, vec![7]);
        assert!(
            forge
                .calls()
                .iter()
                .any(|call| call.starts_with("merge Number(7)"))
        );
    }

    #[test]
    fn requested_merge_is_confirmed_by_a_later_poll() {
        let (dir, db) = temp_db("prq-later-confirmation");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr())).without_direct_confirmation();
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let first = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(first.merge_requested, vec![7]);
        forge.pr.lock().unwrap().as_mut().unwrap().state = "MERGED".into();
        let second = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&db.list_pr_queue().unwrap()[0])],
            |_| {},
        );
        assert_eq!(second.merged, vec![7]);
        assert!(second.dropped.is_empty());
        let confirmed = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(confirmed.status, "merged");
        assert_eq!(
            confirmed.detail.as_deref(),
            Some("merged (confirmed on a later poll)")
        );
    }

    #[test]
    fn later_poll_confirms_requested_merge_predicate() {
        let mut merging = item();
        merging.status = "merging".into();
        assert!(later_poll_confirms_requested_merge(
            &merging, "MERGED", "abc"
        ));

        let mut ready = merging.clone();
        ready.status = "ready".into();
        assert!(!later_poll_confirms_requested_merge(
            &ready, "MERGED", "abc"
        ));
        assert!(!later_poll_confirms_requested_merge(
            &merging, "CLOSED", "abc"
        ));
        assert!(!later_poll_confirms_requested_merge(
            &merging, "MERGED", "def"
        ));
        assert!(!later_poll_confirms_requested_merge(&merging, "MERGED", ""));
    }

    #[test]
    fn offline_merge_error_then_merged_poll_counts_merged() {
        let (dir, db) = temp_db("prq-offline-later-confirmation");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr())).with_merge_error(ForgeError::Offline);
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let first = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(first.merge_unknown, vec![7]);

        forge.pr.lock().unwrap().as_mut().unwrap().state = "MERGED".into();
        let second = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&db.list_pr_queue().unwrap()[0])],
            |_| {},
        );
        assert_eq!(second.merged, vec![7]);
        assert!(second.dropped.is_empty());
    }

    // Positive control: a merge at a different head is still reported as having left the queue.
    #[test]
    fn merged_at_another_head_after_request_is_dropped_not_merged() {
        let (dir, db) = temp_db("prq-other-head-merged");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr())).without_direct_confirmation();
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let first = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(first.merge_requested, vec![7]);
        {
            let mut pr = forge.pr.lock().unwrap();
            let pr = pr.as_mut().unwrap();
            pr.head_ref_oid = "def".into();
            pr.state = "MERGED".into();
        }
        let second = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&db.list_pr_queue().unwrap()[0])],
            |_| {},
        );
        assert_eq!(second.dropped, vec![7]);
        assert!(second.merged.is_empty());
    }

    // Positive control: an externally merged ready row is not attributed to thegn.
    #[test]
    fn externally_merged_ready_row_is_dropped_not_merged() {
        let (dir, db) = temp_db("prq-external-ready-merged");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr()));
        forge.pr.lock().unwrap().as_mut().unwrap().state = "MERGED".into();
        let outcome = drive_queue(
            &cfg(),
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(outcome.dropped, vec![7]);
        assert!(outcome.merged.is_empty());
    }

    // Positive control: an armed auto-merge that is later closed remains a drop.
    #[test]
    fn armed_auto_merge_then_closed_pr_is_dropped_never_merged() {
        let (dir, db) = temp_db("prq-auto-merge-closed");
        let row = enqueue_merge_test_row(&dir, &db);
        let forge = FakeForge::new(Some(green_pr()));
        let first = drive_queue(
            &cfg(),
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |_| {},
        );
        assert_eq!(first.auto_merge_armed, vec![7]);
        forge.pr.lock().unwrap().as_mut().unwrap().state = "CLOSED".into();
        let second = drive_queue(
            &cfg(),
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&db.list_pr_queue().unwrap()[0])],
            |_| {},
        );
        assert_eq!(second.dropped, vec![7]);
        assert!(second.merged.is_empty());
        assert_eq!(db.list_pr_queue().unwrap()[0].status, "closed");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "driver identity fixtures run hermetic git commands"
    )]
    fn git_status(dir: &Path, args: &[&str]) {
        let status = thegn_core::util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    fn ci_agent_config(sentinel: &Path) -> PrQueueConfig {
        PrQueueConfig {
            watch: vec![PrWatchKind::Ci],
            own_prs_only: false,
            agent_command: format!("touch {}", sentinel.display()),
            ..cfg()
        }
    }

    fn assert_ci_agent_held_without_effects(
        checkout: &Path,
        db: &Db,
        row: &PrItem,
        forge: &FakeForge,
        config: &PrQueueConfig,
        sentinel: &Path,
    ) {
        let out = drive_queue(
            config,
            &Config::default(),
            forge,
            checkout,
            db,
            vec![row.clone()],
            |_| {},
        );
        assert!(out.needs_human.contains(&7), "{out:?}");
        assert!(
            forge
                .calls()
                .iter()
                .all(|call| !call.starts_with("rerun") && !call.starts_with("merge")),
            "unexpected forge mutation: {:?}",
            forge.calls()
        );
        assert!(!sentinel.exists(), "agent callback ran");
        let held = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
        assert_eq!(held.ci_rerun_head, None);
        assert_eq!(held.agent_attempts, 0);
    }

    #[test]
    fn origin_moved_to_another_project_holds_before_any_effect() {
        let (dir, db) = temp_db("prq-origin-moved-project");
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        git_status(
            &checkout,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/other/repo",
            ],
        );
        let mut moved = failing_ci_pr("abc");
        moved.url = "https://github.com/other/repo/pull/7".into();
        let forge = FakeForge::new(Some(failing_ci_pr("abc")))
            .with_status_sequence(vec![failing_ci_pr("abc"), moved]);
        let sentinel = dir.path().join("agent-ran");
        let config = ci_agent_config(&sentinel);

        assert_ci_agent_held_without_effects(&checkout, &db, &row, &forge, &config, &sentinel);
        assert!(
            db.list_pr_queue().unwrap()[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("identity"))
        );
    }

    #[test]
    fn forge_host_change_holds_before_any_effect() {
        let (dir, db) = temp_db("prq-forge-host-changed");
        let (_checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let mut changed = green_pr();
        changed.url = "https://github.example.com/me/repo/pull/7".into();
        let forge =
            FakeForge::new(Some(green_pr())).with_status_sequence(vec![green_pr(), changed]);
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        db.update_pr_status(&row.key, "ready", None, None, Some("abc"))
            .unwrap();

        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![row],
            |_| {},
        );
        assert!(out.needs_human.contains(&7), "{out:?}");
        assert!(
            forge
                .calls()
                .iter()
                .all(|call| !call.starts_with("merge") && !call.starts_with("rerun"))
        );
        let held = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
        assert_eq!(held.agent_attempts, 0);
        assert_eq!(held.ci_rerun_head, None);
        assert!(
            held.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("identity"))
        );
    }

    #[test]
    fn deleted_checkout_holds_before_any_effect() {
        let (dir, db) = temp_db("prq-deleted-checkout");
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        std::fs::remove_dir_all(&checkout).unwrap();
        let pr = green_pr();
        let forge = FakeForge::new(Some(pr.clone())).with_status_sequence(vec![pr.clone(), pr]);
        let sentinel = dir.path().join("agent-ran");
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        db.update_pr_status(&row.key, "ready", None, None, Some("abc"))
            .unwrap();

        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            &checkout,
            &db,
            vec![row],
            |_| {},
        );
        assert!(out.needs_human.contains(&7), "{out:?}");
        assert!(
            forge
                .calls()
                .iter()
                .all(|call| !call.starts_with("merge") && !call.starts_with("rerun"))
        );
        assert!(!sentinel.exists());
        let held = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
        assert_eq!(held.agent_attempts, 0);
        assert_eq!(held.ci_rerun_head, None);
        assert!(
            held.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("thegn pr queue rebind --pr 7"))
        );
    }

    #[test]
    fn reused_checkout_path_with_another_repository_holds() {
        let (dir, db) = temp_db("prq-reused-checkout-other-repo");
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        std::fs::remove_dir_all(&checkout).unwrap();
        std::fs::create_dir(&checkout).unwrap();
        git_repo_on_branch(&checkout, "feat");
        git_status(
            &checkout,
            &["remote", "add", "origin", "https://github.com/other/repo"],
        );
        let mut moved = failing_ci_pr("abc");
        moved.url = "https://github.com/other/repo/pull/7".into();
        let forge = FakeForge::new(Some(failing_ci_pr("abc")))
            .with_status_sequence(vec![failing_ci_pr("abc"), moved]);
        let sentinel = dir.path().join("agent-ran");
        let config = ci_agent_config(&sentinel);

        assert_ci_agent_held_without_effects(&checkout, &db, &row, &forge, &config, &sentinel);
    }

    #[test]
    fn renamed_checkout_branch_holds_before_dispatch() {
        let (dir, db) = temp_db("prq-renamed-checkout-branch");
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        git_status(&checkout, &["branch", "-m", "feat-renamed"]);
        let pr = failing_ci_pr("abc");
        let forge = FakeForge::new(Some(pr.clone())).with_status_sequence(vec![pr.clone(), pr]);
        let sentinel = dir.path().join("agent-ran");
        let config = ci_agent_config(&sentinel);

        assert_ci_agent_held_without_effects(&checkout, &db, &row, &forge, &config, &sentinel);
    }

    #[test]
    fn switched_checkout_branch_holds_before_dispatch() {
        let (dir, db) = temp_db("prq-switched-checkout-branch");
        let (checkout, row) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        git_status(&checkout, &["checkout", "-b", "other"]);
        let pr = failing_ci_pr("abc");
        let forge = FakeForge::new(Some(pr.clone())).with_status_sequence(vec![pr.clone(), pr]);
        let sentinel = dir.path().join("agent-ran");
        let config = ci_agent_config(&sentinel);

        assert_ci_agent_held_without_effects(&checkout, &db, &row, &forge, &config, &sentinel);
    }

    #[test]
    fn agent_dispatch_holds_while_ci_autofix_lease_is_live() {
        let (dir, db) = temp_db("prq-agent-lease-held");
        let (checkout, item) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let head = GitLoc::from_db(checkout.to_str().unwrap(), None)
            .git_out(&["rev-parse", "HEAD"])
            .unwrap();
        let request = pr_queue::PrAgentAdmit {
            key: &item.key,
            expected_attempts: 0,
            expected_checkout_gen: item.checkout_gen,
            max_attempts: 3,
            head: &head,
            blocker: "ci",
            detail: "CI autofix dispatch",
            lease_until_ms: crate::pr_agent_lease::lease_until_ms(),
            owner_hint: Some("CI autofix"),
            ci_candidate: None,
        };
        assert!(matches!(
            db.admit_pr_agent(&request).unwrap(),
            pr_queue::PrAgentAdmission::Admitted(_)
        ));
        let sentinel = dir.path().join("agent-must-not-run");
        let config = ci_agent_config(&sentinel);
        let forge = FakeForge::new(Some(failing_ci_pr(&head)));
        let out = drive_queue(
            &config,
            &uncontained_config(),
            &forge,
            &checkout,
            &db,
            vec![item],
            |_| {},
        );
        assert!(!sentinel.exists());
        assert_eq!(db.list_pr_queue().unwrap()[0].agent_attempts, 1);
        assert!(out.blocked.contains(&7), "{out:?}");
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("agent not dispatched")),
            "{out:?}"
        );
    }

    #[test]
    fn leased_row_is_skipped_without_forge_calls_or_writes() {
        let (dir, db) = temp_db("prq-live-lease-refresh-skip");
        let (checkout, item) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let head = GitLoc::from_db(checkout.to_str().unwrap(), None)
            .git_out(&["rev-parse", "HEAD"])
            .unwrap();
        let request = pr_queue::PrAgentAdmit {
            key: &item.key,
            expected_attempts: 0,
            expected_checkout_gen: item.checkout_gen,
            max_attempts: 3,
            head: &head,
            blocker: "ci",
            detail: "agent is changing this PR",
            lease_until_ms: crate::pr_agent_lease::lease_until_ms(),
            owner_hint: Some("active worker"),
            ci_candidate: None,
        };
        assert!(matches!(
            db.admit_pr_agent(&request).unwrap(),
            pr_queue::PrAgentAdmission::Admitted(_)
        ));
        let forge = FakeForge::new(Some(green_pr()));

        let out = drive_queue(
            &cfg(),
            &uncontained_config(),
            &forge,
            &checkout,
            &db,
            vec![item],
            |_| {},
        );

        assert!(forge.calls().is_empty(), "{:?}", forge.calls());
        let row = db.list_pr_queue().unwrap().remove(0);
        assert_eq!(row.status, PrqStatus::AgentRunning.as_str());
        assert_eq!(row.detail.as_deref(), Some("agent is changing this PR"));
        assert_eq!(row.last_head_oid.as_deref(), Some(head.as_str()));
        assert_eq!(row.agent_attempts, 1);
        assert!(out.blocked.contains(&7), "{out:?}");
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("refresh skipped")
                    && warning.contains("held by active worker")),
            "{out:?}"
        );
    }

    #[test]
    fn reattest_refuses_while_a_lease_is_live() {
        let (_, db) = temp_db("prq-reattest-live-lease");
        db.enqueue_bound_pr(
            "/repo",
            7,
            None,
            "feat",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let item = PrItem::from(&row);
        let request = pr_queue::PrAgentAdmit {
            key: &item.key,
            expected_attempts: 0,
            expected_checkout_gen: item.checkout_gen,
            max_attempts: 3,
            head: "abc",
            blocker: "ci",
            detail: "active worker",
            lease_until_ms: crate::pr_agent_lease::lease_until_ms(),
            owner_hint: Some("active worker"),
            ci_candidate: None,
        };
        assert!(matches!(
            db.admit_pr_agent(&request).unwrap(),
            pr_queue::PrAgentAdmission::Admitted(_)
        ));
        let expected = fetched(vec![]);
        let forge = FakeForge::new(Some(green_pr()));

        let result = reattest(
            &db,
            &forge,
            &GitLoc::from_db("/repo", None),
            &item,
            &expected,
        );

        assert!(matches!(result, Err(ReattestRefusal::LeaseLive { .. })));
    }

    #[test]
    fn expired_agent_lease_is_reconciled_before_refresh() {
        let (dir, db) = temp_db("prq-expired-lease-refresh");
        let (checkout, item) =
            enqueue_pr_with_checkout(&dir, &db, 7, "feat", "https://github.com/me/repo/pull/7");
        let head = GitLoc::from_db(checkout.to_str().unwrap(), None)
            .git_out(&["rev-parse", "HEAD"])
            .unwrap();
        let request = pr_queue::PrAgentAdmit {
            key: &item.key,
            expected_attempts: 0,
            expected_checkout_gen: item.checkout_gen,
            max_attempts: 3,
            head: &head,
            blocker: "ci",
            detail: "previous agent",
            lease_until_ms: crate::pr_agent_lease::lease_until_ms(),
            owner_hint: Some("dead worker"),
            ci_candidate: None,
        };
        assert!(matches!(
            db.admit_pr_agent(&request).unwrap(),
            pr_queue::PrAgentAdmission::Admitted(_)
        ));
        rusqlite::Connection::open(dir.path().join("prq-expired-lease-refresh.db"))
            .unwrap()
            .execute(
                "UPDATE pr_queue SET agent_claim_lease_until_ms=0 WHERE key=?1",
                [&item.key],
            )
            .unwrap();

        let forge = FakeForge::new(Some(green_pr()));
        let out = drive_queue(
            &cfg(),
            &uncontained_config(),
            &forge,
            &checkout,
            &db,
            vec![item],
            |_| {},
        );

        assert!(!forge.calls().is_empty(), "{:?}", forge.calls());
        let row = db.list_pr_queue().unwrap().remove(0);
        assert_ne!(row.status, PrqStatus::AgentRunning.as_str());
        assert_eq!(row.agent_attempts, 1);
        assert_eq!(out.warnings.len(), 1, "{out:?}");
        assert!(out.warnings[0].contains("lost its lease"), "{out:?}");
    }

    #[test]
    fn not_started_verdict_is_routed_to_the_refund_before_post_agent_checks() {
        let source = include_str!("pr_driver.rs");
        let production = source
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("test module boundary exists")
            .0;
        let run_call = production
            .find("let verdict = crate::agent_run::run_outcome_cancellable(")
            .expect("PR queue binds the agent run verdict");
        let refund_call = production
            .find("guard.finish_not_started(db, reason)")
            .expect("PR queue refunds and holds a NotStarted lease");
        let post_agent_check = production
            .find("crate::pr_authorship::revalidate_after_agent(")
            .expect("PR queue still has its post-agent authorship check");

        assert!(run_call < refund_call && refund_call < post_agent_check);
    }

    #[test]
    fn not_started_agent_refunds_and_holds_the_pr_needs_human() {
        use crate::pr_authorship::tests::Fixture;

        let fixture = Fixture::new();
        let path = fixture.dir.path().to_str().unwrap();
        let db = &fixture.db;
        db.enqueue_bound_pr(
            path,
            7,
            Some(path),
            "fixture",
            "main",
            "github",
            &fixture.pr.url,
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        db.update_pr_status(
            &row.key,
            PrqStatus::BlockedCi.as_str(),
            None,
            None,
            Some(&fixture.pr.head_ref_oid),
        )
        .unwrap();
        db.set_pr_agent_attempts(&row.key, 1).unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let sentinel = fixture.dir.path().join("agent-must-not-run");
        let mut config = cfg();
        config.own_prs_only = true;
        config.watch = vec![PrWatchKind::Ci];
        config.agent_command = format!(
            "touch {} {{prompt}} {}",
            sentinel.display(),
            "x".repeat(101 * 1024)
        );
        let mut forge = fixture.forge(vec![fixture.proof.clone(), fixture.proof.clone()]);
        forge.pr.status_check_rollup = vec![
            serde_json::from_value(serde_json::json!({"name":"test", "conclusion":"FAILURE"}))
                .unwrap(),
        ];

        let out = drive_queue(
            &config,
            &uncontained_config(),
            &forge,
            fixture.dir.path(),
            db,
            vec![PrItem::from(&row)],
            |_| {},
        );

        let held = db.list_pr_queue().unwrap().remove(0);
        assert!(!sentinel.exists());
        assert_eq!(held.agent_attempts, 1);
        assert_eq!(held.status, PrqStatus::NeedsHuman.as_str());
        assert_eq!(out.needs_human, vec![7]);
        assert!(out.warnings.iter().any(|warning| {
            warning.contains("agent did not start:") && warning.contains("no attempt spent")
        }));
    }

    fn admit_concurrent_lease(db_path: &Path, key: &str, checkout_gen: i64) {
        let other = Db::open_at(db_path).unwrap();
        let request = pr_queue::PrAgentAdmit {
            key,
            expected_attempts: 0,
            expected_checkout_gen: checkout_gen,
            max_attempts: 3,
            head: "abc",
            blocker: "ci",
            detail: "concurrent CI autofix",
            lease_until_ms: crate::pr_agent_lease::lease_until_ms(),
            owner_hint: Some("ci autofix"),
            ci_candidate: None,
        };
        assert!(matches!(
            other.admit_pr_agent(&request).unwrap(),
            pr_queue::PrAgentAdmission::Admitted(_)
        ));
    }

    #[test]
    fn reattest_head_moved_refusal_is_typed_not_matched_on_wording() {
        let (_dir, db) = temp_db("prq-reattest-typed");
        db.enqueue_bound_pr(
            "/repo",
            7,
            None,
            "feat",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let item = PrItem::from(&row);
        let forge = FakeForge::new(Some(green_pr()));
        let mut moved = fetched(vec![]);
        moved.pr.head_ref_oid = "older".into();

        let result = reattest(&db, &forge, &GitLoc::from_db("/repo", None), &item, &moved);

        assert!(matches!(result, Err(ReattestRefusal::HeadMoved)));
        assert_eq!(
            ReattestRefusal::HeadMoved.detail("merge"),
            "head moved before merge; refreshing"
        );
    }

    /// THE-3499: a PR agent admitted (e.g. by CI autofix) after the
    /// top-of-loop lease check but before the pre-merge re-attestation is the
    /// running agent's row, not a needs-human hold.
    #[test]
    fn concurrent_lease_before_merge_reports_agent_running_not_needs_human() {
        let (dir, db) = temp_db("prq-merge-concurrent-lease");
        let row = enqueue_merge_test_row(&dir, &db);
        let db_path = dir.path().join("prq-merge-concurrent-lease.db");
        let (key, checkout_gen) = (row.key.clone(), row.checkout_gen);
        let forge = FakeForge::new(Some(green_pr()))
            .on_first_status(move || admit_concurrent_lease(&db_path, &key, checkout_gen));
        let mut config = cfg();
        config.merge_mode = thegn_core::config::PrMergeMode::Thegn;
        let mut steps = Vec::new();

        let out = drive_queue(
            &config,
            &Config::default(),
            &forge,
            Path::new("/repo"),
            &db,
            vec![PrItem::from(&row)],
            |step| steps.push((step.status.to_owned(), step.detail.to_owned())),
        );

        assert!(out.needs_human.is_empty(), "{out:?}");
        assert_eq!(out.blocked, vec![7], "{out:?}");
        let (status, detail) = steps.last().unwrap();
        assert_eq!(status, PrqStatus::AgentRunning.as_str());
        assert!(detail.contains("a PR agent is running"), "{detail}");
        assert!(!forge.calls().iter().any(|call| call.starts_with("merge")));
        let held = db.list_pr_queue().unwrap().remove(0);
        assert_ne!(held.status, PrqStatus::NeedsHuman.as_str());
    }

    /// THE-3499: a by-number row with a non-UTF-8 repo root must not query
    /// the forge from an empty location (the process cwd).
    #[test]
    fn review_refresh_with_non_utf8_root_and_no_worktree_is_stale() {
        let (_dir, db) = temp_db("prq-review-non-utf8");
        let forge = FakeForge::new(Some(requested_pr()))
            .with_conversation(review_conversation("rename this"));
        let mut number_only = item();
        number_only.worktree = None;
        let Ok(root) = crate::platform::path_from_git_bytes(b"/repo-\xff") else {
            return;
        };
        let mut out = PrOutcome::default();

        let refresh = refresh_review_tasks(
            &cfg(),
            &forge,
            &root,
            &db,
            &number_only,
            &fetched(vec![]),
            &mut out,
        );

        assert!(matches!(refresh, ReviewRefresh::Stale));
        assert!(forge.calls().is_empty(), "{:?}", forge.calls());
        assert!(
            out.warnings
                .iter()
                .any(|warning| warning.contains("review is stale") && warning.contains("UTF-8")),
            "{out:?}"
        );
    }

    /// THE-3499: a DB error from agent admission still reports a step, so the
    /// TUI row does not keep its previous status for the pass.
    #[test]
    fn agent_admission_db_error_steps_the_progress_callback() {
        if crate::agent_run::headless_unsupported().is_some() {
            return;
        }

        use crate::pr_authorship::tests::Fixture;

        let fixture = Fixture::new();
        let path = fixture.dir.path().to_str().unwrap();
        let db = &fixture.db;
        db.enqueue_bound_pr(
            path,
            7,
            Some(path),
            "fixture",
            "main",
            "github",
            &fixture.pr.url,
        )
        .unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        db.update_pr_status(
            &row.key,
            PrqStatus::BlockedCi.as_str(),
            None,
            None,
            Some(&fixture.pr.head_ref_oid),
        )
        .unwrap();
        db.set_pr_agent_attempts(&row.key, 1).unwrap();
        let row = db.list_pr_queue().unwrap().remove(0);
        let sentinel = fixture.dir.path().join("agent-must-not-run");
        let mut config = cfg();
        config.own_prs_only = true;
        config.watch = vec![PrWatchKind::Ci];
        config.agent_command = format!("touch {} {{prompt}}", sentinel.display());
        let mut forge = fixture.forge(vec![fixture.proof.clone(), fixture.proof.clone()]);
        forge.pr.status_check_rollup = vec![
            serde_json::from_value(serde_json::json!({"name":"test", "conclusion":"FAILURE"}))
                .unwrap(),
        ];
        rusqlite::Connection::open(fixture.dir.path().join("fixture.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER deny_admission BEFORE UPDATE OF agent_attempts ON pr_queue BEGIN SELECT RAISE(ABORT, 'denied'); END;",
            )
            .unwrap();
        let mut steps = Vec::new();

        let out = drive_queue(
            &config,
            &uncontained_config(),
            &forge,
            fixture.dir.path(),
            db,
            vec![PrItem::from(&row)],
            |step| steps.push((step.status.to_owned(), step.detail.to_owned())),
        );

        assert!(!sentinel.exists());
        assert_eq!(out.blocked, vec![7], "{out:?}");
        let (status, detail) = steps.last().unwrap();
        assert!(
            detail.contains("could not record the agent dispatch"),
            "{steps:?}"
        );
        let current = db.list_pr_queue().unwrap().remove(0).status;
        assert_eq!(status, &current);
    }
}
