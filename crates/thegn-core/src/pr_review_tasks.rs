//! Pure derivation of durable, per-thread pull-request review tasks.
//!
//! Inputs are THE-27's cached review model plus the existing durable task
//! identities. Outputs are upserts/transitions and a bounded automation event;
//! this module performs no database, forge, process, terminal, or async work.

use crate::agent_task::{
    TaskKind, TaskVars, TemplateError, bound_text, default_prompt, input_max_bytes, render_prompt,
    validate_template,
};
use crate::forge::model::{PrComment, PrReview, ReviewThread};
use crate::issue::{AgentDispatchStatus, ReviewTaskRecord};
use crate::review::{PrReviewSnapshot, format_review_feedback};
use sha2::{Digest, Sha256};

pub const REVIEW_TASK_KIND: &str = "pr_review";
pub const REVIEW_THREAD_EVENT: &str = "pr.thread_unresolved";
pub const MAX_REVIEW_TASK_PROMPT_CHARS: usize = 48 * 1024;
pub const MAX_REVIEW_EVENT_FIELD_CHARS: usize = 8 * 1024;
const MAX_IDENTITY_FIELD_CHARS: usize = 2 * 1024;
const MAX_REVISION_COMMENTS: usize = 64;
const REVIEW_PROMPT_OMISSION_MARKER: &str = "\n... task data omitted ...\n";
const REVIEW_FRAME_MARKERS: [(&str, bool, &str); 6] = [
    ("<remote-body>", true, "remote-body"),
    ("</remote-body>", false, "remote-body"),
    ("<review-comment data>", true, "review-comment data"),
    ("</review-comment data>", false, "review-comment data"),
    ("<submitted-review data>", true, "submitted-review data"),
    ("</submitted-review data>", false, "submitted-review data"),
];
const THREAD_SOURCE_KIND: &str = "review_thread";
const RESOLVED_REVISION_PREFIX: &str = "resolved-at:";
/// Every [`thread_source_key`] starts with this; the decision key does not.
const THREAD_SOURCE_PREFIX: &str = "review_thread:";

/// Stable, non-snapshot facts for one explicitly watched pull request.
#[derive(Debug, Clone, Copy)]
pub struct PrReviewTaskContext<'a> {
    pub forge: &'a str,
    pub repository: &'a str,
    pub pr_url: &'a str,
    pub pr_title: &'a str,
    pub base: &'a str,
    pub worktree_path: &'a str,
    pub role: &'a str,
    /// Empty selects the built-in [`TaskKind::PrReview`] prompt.
    pub prompt_template: &'a str,
}

/// The subset of a durable row needed by the pure reconciler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingReviewTask {
    pub id: i64,
    /// The `pr:<forge>:<repository>#<number>` owner of the row, so a complete
    /// snapshot can find this PR's tasks whose thread is no longer reported.
    pub issue_id: String,
    pub source_key: String,
    pub source_revision: String,
    pub content_revision: String,
    pub pending_source_revision: Option<String>,
    pub pending_content_revision: Option<String>,
    pub status: AgentDispatchStatus,
}

impl From<&ReviewTaskRecord> for ExistingReviewTask {
    fn from(row: &ReviewTaskRecord) -> Self {
        Self {
            id: row.id,
            issue_id: row.issue_id.clone(),
            source_key: row.source_key.clone(),
            source_revision: row.source_revision.clone(),
            content_revision: row.content_revision.clone(),
            pending_source_revision: row.pending_source_revision.clone(),
            pending_content_revision: row.pending_content_revision.clone(),
            status: row.status,
        }
    }
}

/// Bounded wire event emitted only after a create/revision is durably applied.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewTaskEvent {
    pub event: String,
    pub source_key: String,
    pub source_revision: String,
    pub forge: String,
    pub repository: String,
    pub pr_number: u64,
    pub pr_url: String,
    pub pr_title: String,
    pub branch: String,
    pub base: String,
    pub head_oid: String,
    pub thread_id: String,
    pub path: String,
    pub line: Option<u64>,
    pub role: String,
    pub prompt: String,
    pub worktree_path: String,
}

/// One insert/update of the review-task columns on `agent_dispatches`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTaskUpsert {
    pub existing_id: Option<i64>,
    pub issue_id: String,
    pub worktree_path: String,
    pub role: String,
    pub status: AgentDispatchStatus,
    pub source_key: String,
    pub source_revision: String,
    pub content_revision: String,
    pub prompt: String,
    pub expected_head_oid: String,
    pub event: ReviewTaskEvent,
}

/// A source observed resolved (or superseded by real threads).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTaskResolution {
    pub dispatch_id: i64,
    pub source_key: String,
    /// The active revision this transition applies to (the conditional guard).
    pub source_revision: String,
    /// The revision stored on the Done row, when it differs from the active
    /// one. A resolution observed in a snapshot records the resolved thread's
    /// revision, so a later un-resolve with no new comment and the same head
    /// still differs from the stored revision and requeues the task. `None`
    /// keeps the active revision (the handoff's own resolve), so a stale
    /// pre-resolve snapshot is not mistaken for a reopen.
    pub resolved_revision: Option<String>,
    pub forge: String,
    pub repository: String,
    pub pr_number: u64,
    pub thread_id: String,
    pub path: String,
    pub line: Option<u64>,
    pub head_oid: String,
    pub worktree_path: String,
}

/// Drop a pending snapshot that the provider no longer reports: the source
/// returned to the active revision while the task was running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTaskPendingClear {
    pub dispatch_id: i64,
    pub source_key: String,
    /// The active revision, which the current snapshot matches again.
    pub source_revision: String,
    /// The stale pending revision to discard.
    pub pending_source_revision: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewTaskPlan {
    pub upserts: Vec<ReviewTaskUpsert>,
    pub resolutions: Vec<ReviewTaskResolution>,
    pub pending_clears: Vec<ReviewTaskPendingClear>,
}

struct TaskDerivation<'a> {
    prior: Option<&'a ExistingReviewTask>,
    source_key: String,
    source_revision: String,
    content_revision: String,
    thread_id: &'a str,
    path: &'a str,
    line: Option<u64>,
    feedback: String,
}

/// Reconcile one successful snapshot. Callers must not invoke this for a
/// transient fetch failure: absence is not resolution, so the durable roster
/// remains untouched until a real snapshot arrives.
pub fn reconcile_review_tasks(
    snapshot: &PrReviewSnapshot,
    context: PrReviewTaskContext<'_>,
    existing: &[ExistingReviewTask],
) -> Result<ReviewTaskPlan, TemplateError> {
    let template = if context.prompt_template.trim().is_empty() {
        default_prompt(TaskKind::PrReview)
    } else {
        context.prompt_template
    };
    validate_template(template, TaskKind::PrReview.prompt_vars(), false)?;

    let mut plan = ReviewTaskPlan::default();
    let mut has_unresolved_thread = false;
    let mut seen_thread_keys = Vec::with_capacity(snapshot.conversation.threads.len());
    for thread in &snapshot.conversation.threads {
        if thread.id.trim().is_empty() {
            // An opaque provider id is mandatory. Never guess identity from an
            // anchor or comment body: both can legitimately be shared.
            continue;
        }
        let source_key = thread_source_key(&context, snapshot.pr_number, &thread.id);
        seen_thread_keys.push(source_key.clone());
        let prior = existing.iter().find(|task| task.source_key == source_key);
        if thread.resolved {
            let observed_revision = thread_revision(snapshot, thread);
            if let Some(task) = prior.filter(|task| {
                task.status != AgentDispatchStatus::Done
                    || resolved_revision_payload(&task.source_revision)
                        != Some(observed_revision.as_str())
            }) {
                let mut transition = resolution(
                    task,
                    snapshot,
                    &context,
                    &thread.id,
                    &thread.path,
                    thread.line,
                );
                // The resolved thread hashes differently from the unresolved
                // one, so a later reopen is a new revision.
                transition.resolved_revision = Some(resolved_revision_marker(
                    &observed_revision,
                    snapshot.fetched_at,
                ));
                plan.resolutions.push(transition);
            }
            continue;
        }
        has_unresolved_thread = true;
        let source_revision = thread_revision(snapshot, thread);
        let content_revision = thread_content_revision(thread);
        if prior.is_some_and(|task| {
            task.status == AgentDispatchStatus::Done
                && resolved_revision_time(&task.source_revision)
                    .is_some_and(|resolved_at| snapshot.fetched_at <= resolved_at)
        }) {
            // A successful handoff can finish after a refresh fetched the
            // still-unresolved provider state. Its older observation must not
            // reopen the row that the handoff just resolved.
            continue;
        }
        if let Some(task) = prior
            .filter(|task| is_active_run(task.status) && task.source_revision == source_revision)
            && let Some(stale) = task
                .pending_source_revision
                .as_deref()
                .filter(|pending| *pending != source_revision)
        {
            // The source went back to the revision the run is working on, so
            // the pending snapshot is stale and must not be promoted later.
            plan.pending_clears.push(ReviewTaskPendingClear {
                dispatch_id: task.id,
                source_key: task.source_key.clone(),
                source_revision: task.source_revision.clone(),
                pending_source_revision: stale.to_string(),
            });
            continue;
        }
        if prior.is_some_and(|task| {
            task.source_revision == source_revision
                || (is_active_run(task.status)
                    && task.pending_source_revision.as_deref() == Some(source_revision.as_str()))
        }) {
            continue;
        }
        let feedback = format_review_feedback(snapshot, Some(thread));
        plan.upserts.push(build_upsert(
            snapshot,
            &context,
            template,
            TaskDerivation {
                prior,
                source_key,
                source_revision,
                content_revision,
                thread_id: &thread.id,
                path: &thread.path,
                line: thread.line,
                feedback,
            },
        )?);
    }

    if snapshot.conversation.threads_complete {
        // Absence from a complete thread list means the provider no longer
        // has the thread (deleted, or dropped by a force-push). A truncated
        // or legacy snapshot proves nothing, so its absences are ignored.
        let issue_id = review_issue_id(&context, snapshot.pr_number);
        for task in existing.iter().filter(|task| {
            task.issue_id == issue_id
                && task.source_key.starts_with(THREAD_SOURCE_PREFIX)
                && !seen_thread_keys.contains(&task.source_key)
                && (task.status != AgentDispatchStatus::Done
                    || !task.source_revision.starts_with("absent:"))
        }) {
            let mut transition = resolution(
                task,
                snapshot,
                &context,
                "thread no longer reported",
                "",
                None,
            );
            transition.resolved_revision = Some(absent_revision(&task.source_revision));
            plan.resolutions.push(transition);
        }
    }

    let decision_key = decision_source_key(&context, snapshot.pr_number);
    let prior_decision = existing.iter().find(|task| task.source_key == decision_key);
    // A PR-level requested-change body is a fallback only when the provider
    // supplied no thread objects at all. Real threads always own the work.
    // A partial review connection cannot establish whether a later page
    // withdrew a request. Preserve existing fallback work until the history
    // is complete, while still reconciling provider threads above.
    if !snapshot.conversation.reviews_truncated {
        let decision = (snapshot.conversation.threads.is_empty())
            .then(|| requested_change_review(snapshot))
            .flatten();
        if !has_unresolved_thread && let Some(review) = decision {
            let source_revision = decision_revision(snapshot, review);
            let content_revision = decision_content_revision(review);
            if prior_decision.is_none_or(|task| {
                task.source_revision != source_revision
                    && !(is_active_run(task.status)
                        && task.pending_source_revision.as_deref()
                            == Some(source_revision.as_str()))
            }) {
                let feedback = decision_feedback(snapshot, review);
                plan.upserts.push(build_upsert(
                    snapshot,
                    &context,
                    template,
                    TaskDerivation {
                        prior: prior_decision,
                        source_key: decision_key,
                        source_revision,
                        content_revision,
                        thread_id: "review_decision",
                        path: "PR-level",
                        line: None,
                        feedback,
                    },
                )?);
            }
        } else if let Some(task) =
            prior_decision.filter(|task| task.status != AgentDispatchStatus::Done)
        {
            plan.resolutions.push(resolution(
                task,
                snapshot,
                &context,
                "review_decision",
                "PR-level",
                None,
            ));
        }
    }
    Ok(plan)
}

/// Mark the point at which a thread was observed resolved. The timestamp
/// fences snapshots fetched before the handoff's provider mutation completed.
pub fn resolved_revision_marker(source_revision: &str, observed_at: i64) -> String {
    format!("{RESOLVED_REVISION_PREFIX}{observed_at}:{source_revision}")
}

fn resolved_revision_payload(revision: &str) -> Option<&str> {
    let (_, payload) = revision
        .strip_prefix(RESOLVED_REVISION_PREFIX)?
        .split_once(':')?;
    Some(payload)
}

fn resolved_revision_time(revision: &str) -> Option<i64> {
    let (timestamp, _) = revision
        .strip_prefix(RESOLVED_REVISION_PREFIX)?
        .split_once(':')?;
    timestamp.parse().ok()
}

fn is_active_run(status: AgentDispatchStatus) -> bool {
    matches!(
        status,
        AgentDispatchStatus::Spawning | AgentDispatchStatus::Running
    )
}

/// The durable owner id shared by every review task of one pull request.
pub fn review_issue_id(context: &PrReviewTaskContext<'_>, pr_number: u64) -> String {
    format!(
        "pr:{}@{}|{}#{}",
        clean_bounded(context.forge, 128),
        review_host(context.pr_url),
        clean_bounded(context.repository, 512),
        pr_number
    )
}

fn review_host(pr_url: &str) -> String {
    pr_url
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or_default())
        .filter(|host| !host.is_empty() && !host.contains('@'))
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| format!("unknown-host:{}", digest(pr_url)))
}

/// The revision stored when a thread disappears from a complete snapshot. It
/// differs from every thread revision, so the thread reappearing re-tasks it.
fn absent_revision(active: &str) -> String {
    let mut canonical = String::new();
    push_canonical(&mut canonical, "kind", "review_thread_absent", 32);
    push_canonical(&mut canonical, "active", active, MAX_IDENTITY_FIELD_CHARS);
    format!("absent:{}", digest(&canonical))
}

fn build_upsert(
    snapshot: &PrReviewSnapshot,
    context: &PrReviewTaskContext<'_>,
    template: &str,
    derived: TaskDerivation<'_>,
) -> Result<ReviewTaskUpsert, TemplateError> {
    let clean = |value: &str| clean_bounded(value, MAX_REVIEW_EVENT_FIELD_CHARS);
    let bounded = |value: &str, var: &str| {
        bound_text(&clean(value), input_max_bytes(TaskKind::PrReview, var))
    };
    let vars = TaskVars::new()
        .set("branch", bounded(&snapshot.branch, "branch"))
        .set("base", bounded(context.base, "base"))
        .set("worktree", bounded(context.worktree_path, "worktree"))
        .set("pr_number", snapshot.pr_number.to_string())
        .set("pr_url", bounded(context.pr_url, "pr_url"))
        .set("pr_title", bounded(context.pr_title, "pr_title"))
        .set("threads", derived.feedback);
    // Metadata is bounded before interpolation so the formatter's balanced
    // feedback fits whole. Custom templates can still repeat placeholders or
    // carry huge literals, so bound the aggregate at line boundaries and keep
    // every data frame balanced.
    let rendered = render_prompt(template, &vars)?;
    let prompt = bound_review_prompt(&rendered, MAX_REVIEW_TASK_PROMPT_CHARS);
    let status = derived
        .prior
        .map_or(AgentDispatchStatus::Queued, |task| match task.status {
            AgentDispatchStatus::Spawning | AgentDispatchStatus::Running => task.status,
            // A new revision is new actionable work. Human-parked and terminal
            // rows return to the queue; an unchanged revision was filtered above.
            _ => AgentDispatchStatus::Queued,
        });
    let event = ReviewTaskEvent {
        event: REVIEW_THREAD_EVENT.to_string(),
        source_key: derived.source_key.clone(),
        source_revision: derived.source_revision.clone(),
        forge: clean(context.forge),
        repository: clean(context.repository),
        pr_number: snapshot.pr_number,
        pr_url: clean(context.pr_url),
        pr_title: clean(context.pr_title),
        branch: clean(&snapshot.branch),
        base: clean(context.base),
        head_oid: clean(&snapshot.head_oid),
        thread_id: clean(derived.thread_id),
        path: clean(derived.path),
        line: derived.line,
        role: clean(context.role),
        prompt: prompt.clone(),
        worktree_path: clean(context.worktree_path),
    };
    Ok(ReviewTaskUpsert {
        existing_id: derived.prior.map(|task| task.id),
        issue_id: review_issue_id(context, snapshot.pr_number),
        worktree_path: clean(context.worktree_path),
        role: clean(context.role),
        status,
        source_key: derived.source_key,
        source_revision: derived.source_revision,
        content_revision: derived.content_revision,
        prompt,
        expected_head_oid: clean(&snapshot.head_oid),
        event,
    })
}

fn resolution(
    task: &ExistingReviewTask,
    snapshot: &PrReviewSnapshot,
    context: &PrReviewTaskContext<'_>,
    thread_id: &str,
    path: &str,
    line: Option<u64>,
) -> ReviewTaskResolution {
    ReviewTaskResolution {
        dispatch_id: task.id,
        source_key: task.source_key.clone(),
        source_revision: task.source_revision.clone(),
        resolved_revision: None,
        forge: clean_bounded(context.forge, MAX_REVIEW_EVENT_FIELD_CHARS),
        repository: clean_bounded(context.repository, MAX_REVIEW_EVENT_FIELD_CHARS),
        pr_number: snapshot.pr_number,
        thread_id: clean_bounded(thread_id, MAX_REVIEW_EVENT_FIELD_CHARS),
        path: clean_bounded(path, MAX_REVIEW_EVENT_FIELD_CHARS),
        line,
        head_oid: clean_bounded(&snapshot.head_oid, MAX_REVIEW_EVENT_FIELD_CHARS),
        worktree_path: clean_bounded(context.worktree_path, MAX_REVIEW_EVENT_FIELD_CHARS),
    }
}

pub fn thread_source_key(
    context: &PrReviewTaskContext<'_>,
    pr_number: u64,
    thread_id: &str,
) -> String {
    source_key(THREAD_SOURCE_KIND, context, pr_number, thread_id)
}

pub fn decision_source_key(context: &PrReviewTaskContext<'_>, pr_number: u64) -> String {
    source_key("review_decision", context, pr_number, "")
}

fn source_key(
    kind: &str,
    context: &PrReviewTaskContext<'_>,
    pr_number: u64,
    source_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, kind.as_bytes());
    hash_field(&mut hasher, context.forge.as_bytes());
    hash_field(&mut hasher, review_host(context.pr_url).as_bytes());
    hash_field(&mut hasher, context.repository.as_bytes());
    hash_field(&mut hasher, pr_number.to_string().as_bytes());
    hash_field(&mut hasher, source_id.as_bytes());
    format!(
        "{kind}:sha256:{}",
        crate::util::hex_lower(hasher.finalize())
    )
}

fn thread_revision(snapshot: &PrReviewSnapshot, thread: &ReviewThread) -> String {
    let mut canonical = thread_revision_prefix(thread);
    push_canonical(
        &mut canonical,
        "head",
        &snapshot.head_oid,
        MAX_IDENTITY_FIELD_CHARS,
    );
    digest(&canonical)
}

/// Revision of review feedback independent of the PR head. An active handoff
/// can therefore accept a refresh that observed its own verified push while
/// still rejecting a genuinely new comment or anchor change.
pub fn thread_content_revision(thread: &ReviewThread) -> String {
    digest(&thread_revision_prefix(thread))
}

fn thread_revision_prefix(thread: &ReviewThread) -> String {
    let mut canonical = String::new();
    push_canonical(
        &mut canonical,
        "thread",
        &thread.id,
        MAX_IDENTITY_FIELD_CHARS,
    );
    push_canonical(
        &mut canonical,
        "resolved",
        if thread.resolved { "1" } else { "0" },
        1,
    );
    push_canonical(
        &mut canonical,
        "path",
        &thread.path,
        MAX_REVIEW_EVENT_FIELD_CHARS,
    );
    push_canonical(
        &mut canonical,
        "line",
        &thread
            .line
            .map_or_else(String::new, |line| line.to_string()),
        32,
    );
    push_canonical(
        &mut canonical,
        "hunk",
        &thread.diff_hunk,
        MAX_REVIEW_EVENT_FIELD_CHARS,
    );
    push_canonical(
        &mut canonical,
        "comment_count",
        &thread.comments.len().to_string(),
        32,
    );
    // The newest comments carry the feedback that matters, so a long thread
    // hashes its tail: an edit or a delete-plus-add past the first window still
    // revises the task. A thread within the window hashes exactly as before.
    let skip = thread.comments.len().saturating_sub(MAX_REVISION_COMMENTS);
    for comment in thread.comments.iter().skip(skip) {
        push_comment(&mut canonical, comment);
    }
    digest(&canonical)
}

fn decision_revision(snapshot: &PrReviewSnapshot, review: &PrReview) -> String {
    let mut canonical = String::new();
    push_canonical(&mut canonical, "kind", "review_decision", 32);
    push_canonical(
        &mut canonical,
        "head",
        &snapshot.head_oid,
        MAX_IDENTITY_FIELD_CHARS,
    );
    push_canonical(&mut canonical, "author", &review.author, 256);
    push_canonical(&mut canonical, "state", &review.state, 64);
    push_canonical(
        &mut canonical,
        "submitted",
        &review.submitted_at,
        MAX_IDENTITY_FIELD_CHARS,
    );
    push_canonical(
        &mut canonical,
        "body",
        &review.body,
        MAX_REVIEW_EVENT_FIELD_CHARS,
    );
    digest(&canonical)
}

fn decision_content_revision(review: &PrReview) -> String {
    let mut canonical = String::new();
    push_canonical(&mut canonical, "kind", "review_decision", 32);
    push_canonical(&mut canonical, "author", &review.author, 256);
    push_canonical(&mut canonical, "state", &review.state, 64);
    push_canonical(
        &mut canonical,
        "submitted",
        &review.submitted_at,
        MAX_IDENTITY_FIELD_CHARS,
    );
    push_canonical(
        &mut canonical,
        "body",
        &review.body,
        MAX_REVIEW_EVENT_FIELD_CHARS,
    );
    digest(&canonical)
}

fn push_comment(canonical: &mut String, comment: &PrComment) {
    push_canonical(
        canonical,
        "comment_id",
        &comment.id,
        MAX_IDENTITY_FIELD_CHARS,
    );
    push_canonical(canonical, "author", &comment.author, 256);
    push_canonical(
        canonical,
        "created",
        &comment.created_at,
        MAX_IDENTITY_FIELD_CHARS,
    );
    push_canonical(
        canonical,
        "body",
        &comment.body,
        MAX_REVIEW_EVENT_FIELD_CHARS,
    );
}

fn push_canonical(out: &mut String, label: &str, value: &str, max_chars: usize) {
    let value = clean_bounded(value, max_chars);
    out.push_str(label);
    out.push(':');
    out.push_str(&value.len().to_string());
    out.push(':');
    out.push_str(&value);
    out.push('\n');
}

fn hash_field(hasher: &mut Sha256, value: &[u8]) {
    hasher.update(value.len().to_be_bytes());
    hasher.update(value);
}

fn digest(canonical: &str) -> String {
    format!(
        "sha256:{}",
        crate::util::hex_lower(Sha256::digest(canonical.as_bytes()))
    )
}

/// The newest `CHANGES_REQUESTED` review with a body that still stands: its
/// author has not since approved or had a review dismissed. A request the
/// reviewer later withdrew by approving must not keep (re)queueing work on
/// every head move. Reviews are in chronological order.
pub fn requested_change_review(snapshot: &PrReviewSnapshot) -> Option<&PrReview> {
    let reviews = &snapshot.conversation.reviews;
    reviews
        .iter()
        .enumerate()
        .rev()
        .find(|(index, review)| {
            review.state.eq_ignore_ascii_case("CHANGES_REQUESTED")
                && !review.body.trim().is_empty()
                && !reviews[index + 1..].iter().any(|later| {
                    !review.author.trim().is_empty()
                        && !later.author.trim().is_empty()
                        && later
                            .author
                            .trim()
                            .eq_ignore_ascii_case(review.author.trim())
                        && (later.state.eq_ignore_ascii_case("APPROVED")
                            || later.state.eq_ignore_ascii_case("DISMISSED"))
                })
        })
        .map(|(_, review)| review)
}

fn decision_feedback(snapshot: &PrReviewSnapshot, review: &PrReview) -> String {
    let mut decision_snapshot = snapshot.clone();
    decision_snapshot.conversation.comments.clear();
    decision_snapshot.conversation.threads.clear();
    decision_snapshot.conversation.reviews = vec![review.clone()];
    format!(
        "Location: PR-level\n{}",
        format_review_feedback(&decision_snapshot, None)
    )
}

fn clean_bounded(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .filter(|ch| !matches!(*ch as u32, 0x00..=0x08 | 0x0b..=0x1f | 0x7f..=0x9f))
        .take(max_chars)
        .collect()
}

fn update_review_frames(mut rest: &str, stack: &mut Vec<&'static str>) {
    loop {
        let mut found: Option<(usize, &'static str, bool, &'static str)> = None;
        for (marker, opening, frame) in REVIEW_FRAME_MARKERS {
            if let Some(index) = rest.find(marker)
                && found.is_none_or(|(best, _, _, _)| index < best)
            {
                found = Some((index, marker, opening, frame));
            }
        }
        let Some((index, marker, opening, frame)) = found else {
            break;
        };
        if opening {
            stack.push(frame);
        } else if stack.last() == Some(&frame) {
            stack.pop();
        }
        rest = &rest[index + marker.len()..];
    }
}

fn floor_utf8_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Bound a rendered review prompt without slicing through a data frame. Whole
/// lines are retained from the head and tail, open frames in the head are
/// closed before the omission marker, and the tail starts outside any frame.
fn bound_review_prompt(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let marker = if REVIEW_PROMPT_OMISSION_MARKER.len() <= max_bytes {
        REVIEW_PROMPT_OMISSION_MARKER
    } else {
        ""
    };
    let content_budget = max_bytes - marker.len();
    let head_budget = content_budget / 2;
    let tail_budget = content_budget - head_budget;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut depth_before = Vec::with_capacity(lines.len() + 1);
    let mut frame_stack: Vec<&'static str> = Vec::new();
    depth_before.push(0);
    for line in &lines {
        update_review_frames(line, &mut frame_stack);
        depth_before.push(frame_stack.len());
    }

    let mut head = String::new();
    let mut head_stack: Vec<&'static str> = Vec::new();
    let mut head_lines = 0;
    for (index, line) in lines.iter().enumerate() {
        let mut trial_stack = head_stack.clone();
        update_review_frames(line, &mut trial_stack);
        let closures: usize = trial_stack.iter().map(|frame| frame.len() + 3).sum();
        if head.len() + line.len() + closures <= head_budget {
            head.push_str(line);
            head_stack = trial_stack;
            head_lines = index + 1;
            continue;
        }
        // An oversized literal line with no frame tag can still contribute its
        // prefix; a tag-bearing line is dropped whole to avoid a partial tag.
        let has_frame_marker = REVIEW_FRAME_MARKERS
            .iter()
            .any(|(marker, _, _)| line.contains(marker));
        if !has_frame_marker {
            let closures: usize = head_stack.iter().map(|frame| frame.len() + 3).sum();
            let allowed = head_budget.saturating_sub(head.len() + closures);
            if allowed > 0 {
                let end = floor_utf8_boundary(line, allowed);
                if end > 0 {
                    head.push_str(&line[..end]);
                    head_lines = index + 1;
                }
            }
        }
        break;
    }
    for frame in head_stack.iter().rev() {
        head.push_str("</");
        head.push_str(frame);
        head.push('>');
    }

    let mut suffix_len = vec![0usize; lines.len() + 1];
    for index in (0..lines.len()).rev() {
        suffix_len[index] = suffix_len[index + 1].saturating_add(lines[index].len());
    }
    let tail_start = (head_lines..lines.len())
        .find(|&index| depth_before[index] == 0 && suffix_len[index] <= tail_budget)
        .unwrap_or(lines.len());
    let mut out = String::with_capacity(max_bytes);
    out.push_str(&head);
    out.push_str(marker);
    for line in &lines[tail_start..] {
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::model::{PrConversation, PrReview};

    fn context<'a>() -> PrReviewTaskContext<'a> {
        PrReviewTaskContext {
            forge: "github",
            repository: "acme/widget",
            pr_url: "https://github.com/acme/widget/pull/22",
            pr_title: "Handle feedback",
            base: "main",
            worktree_path: "/wt/feature",
            role: "coder",
            prompt_template: default_prompt(TaskKind::PrReview),
        }
    }

    fn thread(resolved: bool, body: &str) -> ReviewThread {
        ReviewThread {
            id: "PRRT_kwDOabc".into(),
            path: "src/lib.rs".into(),
            line: Some(42),
            resolved,
            comments: vec![PrComment {
                id: "C1".into(),
                author: "reviewer".into(),
                body: body.into(),
                created_at: "2026-08-30T12:00:00Z".into(),
            }],
            diff_hunk: "@@ -40,1 +40,2 @@".into(),
        }
    }

    fn snapshot(thread: ReviewThread) -> PrReviewSnapshot {
        PrReviewSnapshot {
            worktree_key: "/wt/feature".into(),
            branch: "feature".into(),
            pr_number: 22,
            head_oid: "abc123".into(),
            conversation: PrConversation {
                threads: vec![thread],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn existing(upsert: &ReviewTaskUpsert, status: AgentDispatchStatus) -> ExistingReviewTask {
        ExistingReviewTask {
            id: 7,
            issue_id: upsert.issue_id.clone(),
            source_key: upsert.source_key.clone(),
            source_revision: upsert.source_revision.clone(),
            content_revision: upsert.content_revision.clone(),
            pending_source_revision: None,
            pending_content_revision: None,
            status,
        }
    }

    #[test]
    fn identical_thread_is_a_no_op() {
        let snapshot = snapshot(thread(false, "please change this"));
        let first = reconcile_review_tasks(&snapshot, context(), &[]).unwrap();
        let prior = existing(&first.upserts[0], AgentDispatchStatus::Queued);
        let second = reconcile_review_tasks(&snapshot, context(), &[prior]).unwrap();
        assert!(second.upserts.is_empty());
        assert!(second.resolutions.is_empty());
    }

    #[test]
    fn new_comment_revises_the_same_row_without_a_concurrent_run() {
        let before = snapshot(thread(false, "first"));
        let first = reconcile_review_tasks(&before, context(), &[]).unwrap();
        let prior = existing(&first.upserts[0], AgentDispatchStatus::Running);
        let mut after = before.clone();
        after.conversation.threads[0].comments.push(PrComment {
            id: "C2".into(),
            body: "follow-up".into(),
            ..Default::default()
        });
        let revised = reconcile_review_tasks(&after, context(), &[prior]).unwrap();
        assert_eq!(revised.upserts.len(), 1);
        assert_eq!(revised.upserts[0].existing_id, Some(7));
        assert_eq!(revised.upserts[0].status, AgentDispatchStatus::Running);
        assert_ne!(
            revised.upserts[0].source_revision,
            first.upserts[0].source_revision
        );
    }

    #[test]
    fn active_refresh_emits_each_pending_revision_only_once() {
        let before = snapshot(thread(false, "first"));
        let first = reconcile_review_tasks(&before, context(), &[]).unwrap();
        let mut after = before.clone();
        after.head_oid = "new-head".into();
        let pending = reconcile_review_tasks(
            &after,
            context(),
            &[ExistingReviewTask {
                id: 7,
                issue_id: first.upserts[0].issue_id.clone(),
                source_key: first.upserts[0].source_key.clone(),
                source_revision: first.upserts[0].source_revision.clone(),
                content_revision: first.upserts[0].content_revision.clone(),
                pending_source_revision: None,
                pending_content_revision: None,
                status: AgentDispatchStatus::Running,
            }],
        )
        .unwrap();
        assert_eq!(pending.upserts.len(), 1);
        let unchanged = reconcile_review_tasks(
            &after,
            context(),
            &[ExistingReviewTask {
                id: 7,
                issue_id: first.upserts[0].issue_id.clone(),
                source_key: pending.upserts[0].source_key.clone(),
                source_revision: first.upserts[0].source_revision.clone(),
                content_revision: first.upserts[0].content_revision.clone(),
                pending_source_revision: Some(pending.upserts[0].source_revision.clone()),
                pending_content_revision: Some(pending.upserts[0].content_revision.clone()),
                status: AgentDispatchStatus::Running,
            }],
        )
        .unwrap();
        assert!(unchanged.upserts.is_empty());
    }

    #[test]
    fn content_revision_ignores_head_but_changes_for_feedback() {
        let first = snapshot(thread(false, "first"));
        let mut moved = first.clone();
        moved.head_oid = "other-head".into();
        assert_eq!(
            thread_content_revision(&first.conversation.threads[0]),
            thread_content_revision(&moved.conversation.threads[0])
        );
        moved.conversation.threads[0].comments[0].body = "new comment".into();
        assert_ne!(
            thread_content_revision(&first.conversation.threads[0]),
            thread_content_revision(&moved.conversation.threads[0])
        );
    }

    #[test]
    fn resolved_thread_transitions_the_existing_task() {
        let before = snapshot(thread(false, "fix"));
        let first = reconcile_review_tasks(&before, context(), &[]).unwrap();
        let prior = existing(&first.upserts[0], AgentDispatchStatus::Running);
        let resolved = snapshot(thread(true, "fix"));
        let plan = reconcile_review_tasks(&resolved, context(), &[prior]).unwrap();
        assert!(plan.upserts.is_empty());
        assert_eq!(plan.resolutions.len(), 1);
        assert_eq!(plan.resolutions[0].dispatch_id, 7);
    }

    #[test]
    fn reopened_thread_after_observed_resolution_is_requeued() {
        let open = snapshot(thread(false, "fix"));
        let first = reconcile_review_tasks(&open, context(), &[]).unwrap();
        let queued = existing(&first.upserts[0], AgentDispatchStatus::Queued);
        let mut resolved_snapshot = snapshot(thread(true, "fix"));
        resolved_snapshot.fetched_at = 2;
        let resolved = reconcile_review_tasks(&resolved_snapshot, context(), &[queued]).unwrap();
        let transition = &resolved.resolutions[0];
        let stored = transition
            .resolved_revision
            .clone()
            .expect("an observed resolution stores the resolved revision");
        assert_ne!(stored, first.upserts[0].source_revision);

        // Un-resolved with no new comment and the same head.
        let mut done = existing(&first.upserts[0], AgentDispatchStatus::Done);
        done.source_revision = stored;
        let mut reopened_snapshot = open.clone();
        reopened_snapshot.fetched_at = 3;
        let reopened = reconcile_review_tasks(&reopened_snapshot, context(), &[done]).unwrap();
        assert_eq!(reopened.upserts.len(), 1);
        assert_eq!(reopened.upserts[0].existing_id, Some(7));
        assert_eq!(reopened.upserts[0].status, AgentDispatchStatus::Queued);
    }

    #[test]
    fn resolved_refresh_refreshes_a_legacy_done_row_revision() {
        let open = snapshot(thread(false, "fix"));
        let first = reconcile_review_tasks(&open, context(), &[]).unwrap();
        let mut legacy_done = existing(&first.upserts[0], AgentDispatchStatus::Done);
        let resolved = snapshot(thread(true, "fix"));
        let plan = reconcile_review_tasks(&resolved, context(), &[legacy_done.clone()]).unwrap();
        assert_eq!(plan.resolutions.len(), 1);
        let resolution = &plan.resolutions[0];
        legacy_done.source_revision = resolution.resolved_revision.clone().unwrap();
        let unchanged = reconcile_review_tasks(&resolved, context(), &[legacy_done]).unwrap();
        assert!(unchanged.resolutions.is_empty());
        assert!(unchanged.upserts.is_empty());
    }

    #[test]
    fn stale_snapshot_after_the_handoffs_own_resolve_is_not_a_reopen() {
        // The handoff records its resolution time; an older refresh still
        // showing the thread unresolved must not requeue the Done task.
        let mut open = snapshot(thread(false, "fix"));
        open.fetched_at = 1;
        let first = reconcile_review_tasks(&open, context(), &[]).unwrap();
        let done = ExistingReviewTask {
            source_revision: resolved_revision_marker(&first.upserts[0].source_revision, 2),
            ..existing(&first.upserts[0], AgentDispatchStatus::Done)
        };
        let plan = reconcile_review_tasks(&open, context(), &[done]).unwrap();
        assert!(plan.upserts.is_empty());
    }

    #[test]
    fn pre_resolution_head_refresh_is_fenced_but_later_unresolve_requeues() {
        let mut initial = snapshot(thread(false, "fix"));
        initial.fetched_at = 10;
        let first = reconcile_review_tasks(&initial, context(), &[]).unwrap();
        let mut stale = initial.clone();
        stale.head_oid = "agent-pushed-head".into();
        stale.fetched_at = 20;
        let done = ExistingReviewTask {
            source_revision: resolved_revision_marker(&first.upserts[0].source_revision, 30),
            ..existing(&first.upserts[0], AgentDispatchStatus::Done)
        };

        let before_resolution =
            reconcile_review_tasks(&stale, context(), std::slice::from_ref(&done)).unwrap();
        assert!(before_resolution.upserts.is_empty());

        let mut reopened = stale;
        reopened.fetched_at = 31;
        let after_resolution = reconcile_review_tasks(&reopened, context(), &[done]).unwrap();
        assert_eq!(after_resolution.upserts.len(), 1);
        assert_eq!(
            after_resolution.upserts[0].status,
            AgentDispatchStatus::Queued
        );
    }

    #[test]
    fn snapshot_back_at_the_active_revision_clears_a_stale_pending_one() {
        let at_r1 = snapshot(thread(false, "fix"));
        let first = reconcile_review_tasks(&at_r1, context(), &[]).unwrap();
        let mut moved = at_r1.clone();
        moved.head_oid = "moved-head".into();
        let pending = reconcile_review_tasks(&moved, context(), &[]).unwrap();
        let mut running = existing(&first.upserts[0], AgentDispatchStatus::Running);
        running.pending_source_revision = Some(pending.upserts[0].source_revision.clone());
        running.pending_content_revision = Some(pending.upserts[0].content_revision.clone());

        let plan = reconcile_review_tasks(&at_r1, context(), &[running.clone()]).unwrap();
        assert!(plan.upserts.is_empty());
        assert_eq!(
            plan.pending_clears,
            vec![ReviewTaskPendingClear {
                dispatch_id: 7,
                source_key: running.source_key.clone(),
                source_revision: first.upserts[0].source_revision.clone(),
                pending_source_revision: pending.upserts[0].source_revision.clone(),
            }]
        );

        // If promotion wins the DB race, the refresh's clear misses and a
        // retry against the queued row must replace the now-stale revision.
        let promoted = ExistingReviewTask {
            source_revision: pending.upserts[0].source_revision.clone(),
            content_revision: pending.upserts[0].content_revision.clone(),
            pending_source_revision: None,
            pending_content_revision: None,
            status: AgentDispatchStatus::Queued,
            ..running.clone()
        };
        let retry = reconcile_review_tasks(&at_r1, context(), &[promoted]).unwrap();
        assert_eq!(retry.upserts.len(), 1);
        assert_eq!(retry.upserts[0].status, AgentDispatchStatus::Queued);

        // The pending snapshot still current: nothing to clear or revise.
        let plan = reconcile_review_tasks(&moved, context(), &[running]).unwrap();
        assert!(plan.upserts.is_empty());
        assert!(plan.pending_clears.is_empty());
    }

    #[test]
    fn thread_missing_from_a_complete_snapshot_resolves_its_task() {
        let open = snapshot(thread(false, "fix"));
        let first = reconcile_review_tasks(&open, context(), &[]).unwrap();
        let mut other_pr = existing(&first.upserts[0], AgentDispatchStatus::Queued);
        other_pr.id = 8;
        other_pr.source_key = thread_source_key(&context(), 23, "PRRT_kwDOabc");
        other_pr.issue_id = "pr:github:acme/widget#23".into();
        let waiting = existing(&first.upserts[0], AgentDispatchStatus::WaitingHuman);
        let roster = [waiting, other_pr];

        let mut gone = open.clone();
        gone.conversation.threads.clear();
        // A truncated or unknown-completeness snapshot proves nothing.
        let plan = reconcile_review_tasks(&gone, context(), &roster).unwrap();
        assert!(plan.resolutions.is_empty());

        gone.conversation.threads_complete = true;
        let plan = reconcile_review_tasks(&gone, context(), &roster).unwrap();
        assert_eq!(plan.resolutions.len(), 1, "only this PR's thread task");
        assert_eq!(plan.resolutions[0].dispatch_id, 7);
        let stored = plan.resolutions[0].resolved_revision.clone().unwrap();
        assert_ne!(stored, first.upserts[0].source_revision);

        // The thread coming back re-tasks it.
        let mut done = existing(&first.upserts[0], AgentDispatchStatus::Done);
        done.source_revision = stored;
        let back = reconcile_review_tasks(&open, context(), &[done]).unwrap();
        assert_eq!(back.upserts.len(), 1);

        // A thread still present in a complete snapshot is not resolved.
        let mut present = open.clone();
        present.conversation.threads_complete = true;
        let queued = existing(&first.upserts[0], AgentDispatchStatus::Queued);
        let plan = reconcile_review_tasks(&present, context(), &[queued]).unwrap();
        assert!(plan.resolutions.is_empty());
    }

    #[test]
    fn complete_snapshot_absence_is_scoped_to_the_forge_host() {
        let open = snapshot(thread(false, "fix"));
        let github = reconcile_review_tasks(&open, context(), &[]).unwrap();
        let mut enterprise_context = context();
        enterprise_context.pr_url = "https://example-host/acme/widget/pull/22";
        let enterprise = reconcile_review_tasks(&open, enterprise_context, &[]).unwrap();
        assert_ne!(
            github.upserts[0].source_key,
            enterprise.upserts[0].source_key
        );
        assert_ne!(github.upserts[0].issue_id, enterprise.upserts[0].issue_id);

        let mut complete_without_threads = open;
        complete_without_threads.conversation.threads.clear();
        complete_without_threads.conversation.threads_complete = true;
        let only_enterprise = ExistingReviewTask {
            id: 99,
            issue_id: enterprise.upserts[0].issue_id.clone(),
            source_key: enterprise.upserts[0].source_key.clone(),
            source_revision: enterprise.upserts[0].source_revision.clone(),
            content_revision: enterprise.upserts[0].content_revision.clone(),
            pending_source_revision: None,
            pending_content_revision: None,
            status: AgentDispatchStatus::Queued,
        };
        let plan = reconcile_review_tasks(&complete_without_threads, context(), &[only_enterprise])
            .unwrap();
        assert!(
            plan.resolutions.is_empty(),
            "another host's roster is untouched"
        );
    }

    #[test]
    fn revision_tracks_edits_past_the_first_comment_window() {
        let mut long = thread(false, "first");
        for index in 2..=70 {
            long.comments.push(PrComment {
                id: format!("C{index}"),
                author: "reviewer".into(),
                body: format!("comment {index}"),
                created_at: "2026-08-30T12:00:00Z".into(),
            });
        }
        let before = thread_content_revision(&long);
        let mut edited = long.clone();
        edited.comments[65].body = "edited feedback".into();
        assert_ne!(before, thread_content_revision(&edited));

        // Delete one comment and add one past the window: same count.
        let mut churned = long.clone();
        churned.comments.remove(66);
        churned.comments.push(PrComment {
            id: "C71".into(),
            body: "newer feedback".into(),
            ..Default::default()
        });
        assert_eq!(churned.comments.len(), long.comments.len());
        assert_ne!(before, thread_content_revision(&churned));
    }

    #[test]
    fn thread_and_review_decision_have_distinct_source_identity() {
        let context = context();
        assert_ne!(
            thread_source_key(&context, 22, "review_decision"),
            decision_source_key(&context, 22)
        );
        let mut decision = snapshot(thread(false, "unused"));
        decision.conversation.threads.clear();
        decision.conversation.reviews = vec![PrReview {
            state: "CHANGES_REQUESTED".into(),
            body: "Please add a test".into(),
            ..Default::default()
        }];
        let plan = reconcile_review_tasks(&decision, context, &[]).unwrap();
        assert_eq!(plan.upserts.len(), 1);
        assert_eq!(plan.upserts[0].event.thread_id, "review_decision");
        assert!(plan.upserts[0].prompt.contains("Location: PR-level"));
    }

    #[test]
    fn a_change_request_the_reviewer_later_approved_is_not_work() {
        let review = |author: &str, state: &str, body: &str| PrReview {
            author: author.into(),
            state: state.into(),
            body: body.into(),
            ..Default::default()
        };
        let mut decision = snapshot(thread(false, "unused"));
        decision.conversation.threads.clear();
        decision.conversation.reviews = vec![
            review("alice", "CHANGES_REQUESTED", "Please add a test"),
            review("alice", "APPROVED", ""),
        ];
        let plan = reconcile_review_tasks(&decision, context(), &[]).unwrap();
        assert!(plan.upserts.is_empty(), "the request was withdrawn");

        // A Done decision task is not requeued when the head moves after the
        // approval (the revision includes the head).
        let mut requested = decision.clone();
        requested.conversation.reviews.truncate(1);
        let first = reconcile_review_tasks(&requested, context(), &[]).unwrap();
        let prior = existing(&first.upserts[0], AgentDispatchStatus::Done);
        decision.head_oid = "pushed-fix".into();
        let plan = reconcile_review_tasks(&decision, context(), &[prior]).unwrap();
        assert!(plan.upserts.is_empty());

        // Another reviewer's approval does not withdraw alice's request.
        decision.conversation.reviews[1].author = "bob".into();
        let plan = reconcile_review_tasks(&decision, context(), &[]).unwrap();
        assert_eq!(plan.upserts.len(), 1);
        // A dismissed review withdraws it too.
        decision.conversation.reviews[1] = review("alice", "DISMISSED", "");
        let plan = reconcile_review_tasks(&decision, context(), &[]).unwrap();
        assert!(plan.upserts.is_empty());
    }

    #[test]
    fn authorless_later_review_cannot_withdraw_a_change_request() {
        let mut requested = snapshot(thread(false, "unused"));
        requested.conversation.threads.clear();
        requested.conversation.reviews = vec![PrReview {
            state: "CHANGES_REQUESTED".into(),
            body: "Please add a test".into(),
            ..Default::default()
        }];
        let first = reconcile_review_tasks(&requested, context(), &[]).unwrap();
        let prior = existing(&first.upserts[0], AgentDispatchStatus::Queued);

        requested.conversation.reviews.push(PrReview {
            state: "APPROVED".into(),
            ..Default::default()
        });
        assert!(requested_change_review(&requested).is_some());
        let plan = reconcile_review_tasks(&requested, context(), &[prior]).unwrap();
        assert!(
            plan.resolutions.is_empty(),
            "unknown reviewer cannot withdraw work"
        );
        assert!(
            plan.upserts.is_empty(),
            "the still-current request is unchanged"
        );
    }

    #[test]
    fn partial_github_review_page_preserves_fallback_task() {
        let mut requested = snapshot(thread(false, "unused"));
        requested.conversation.threads.clear();
        requested.conversation.reviews = vec![PrReview {
            author: "alice".into(),
            state: "CHANGES_REQUESTED".into(),
            body: "Please add a test".into(),
            ..Default::default()
        }];
        let first = reconcile_review_tasks(&requested, context(), &[]).unwrap();
        let prior = existing(&first.upserts[0], AgentDispatchStatus::Queued);

        // Page 1 ends with Alice's request. An approval at review 101 is not
        // present, so this provider response cannot justify resolving work.
        let conversation = crate::forge::model::parse_conversation(&serde_json::json!({
            "data": {"repository": {"pullRequest": {
                "reviews": {
                    "nodes": [{
                        "author": {"login": "alice"},
                        "state": "CHANGES_REQUESTED",
                        "body": "Please add a test"
                    }],
                    "pageInfo": {"hasNextPage": true, "endCursor": "review-100"}
                },
                "reviewThreads": {"nodes": []}
            }}}
        }));
        assert!(conversation.reviews_truncated);
        let partial = PrReviewSnapshot {
            conversation,
            ..requested
        };
        let plan = reconcile_review_tasks(&partial, context(), &[prior]).unwrap();
        assert!(plan.upserts.is_empty());
        assert!(plan.resolutions.is_empty());
    }

    #[test]
    fn prompt_and_event_remote_text_are_bounded_and_sanitized() {
        let hostile = format!("{}\u{1b}[2J", "x".repeat(MAX_REVIEW_TASK_PROMPT_CHARS * 2));
        let snapshot = snapshot(thread(false, &hostile));
        let plan = reconcile_review_tasks(&snapshot, context(), &[]).unwrap();
        let task = &plan.upserts[0];
        assert!(task.prompt.chars().count() <= MAX_REVIEW_TASK_PROMPT_CHARS);
        assert!(!task.prompt.contains('\u{1b}'));
        for field in [
            &task.event.pr_title,
            &task.event.thread_id,
            &task.event.path,
            &task.event.prompt,
        ] {
            assert!(!field.chars().any(|ch| ch == '\u{1b}'));
        }
    }

    #[test]
    fn oversized_remote_text_cannot_cut_off_the_prompt_rules() {
        // Remote PR metadata and reviewer text that together exceed the prompt
        // cap must not truncate away the trailing rules block (do not resolve,
        // merge, close or approve): the bound keeps the head and the tail.
        let title = "t".repeat(MAX_REVIEW_EVENT_FIELD_CHARS);
        let base = "b".repeat(MAX_REVIEW_EVENT_FIELD_CHARS);
        let mut ctx = context();
        ctx.pr_title = &title;
        ctx.base = &base;
        let mut hostile = snapshot(thread(false, &"x".repeat(MAX_REVIEW_EVENT_FIELD_CHARS)));
        hostile.branch = "f".repeat(MAX_REVIEW_EVENT_FIELD_CHARS);
        for index in 2..=4 {
            hostile.conversation.threads[0].comments.push(PrComment {
                id: format!("C{index}"),
                author: "reviewer".into(),
                body: "y".repeat(MAX_REVIEW_EVENT_FIELD_CHARS),
                created_at: "2026-08-30T12:00:00Z".into(),
            });
        }
        let plan = reconcile_review_tasks(&hostile, ctx, &[]).unwrap();
        let prompt = &plan.upserts[0].prompt;
        assert!(
            prompt.len() <= MAX_REVIEW_TASK_PROMPT_CHARS,
            "{} bytes",
            prompt.len()
        );
        assert!(prompt.starts_with("You are addressing review feedback"));
        assert!(prompt.contains("Location: src/lib.rs:42"));
        assert_eq!(
            prompt.matches("<remote-body>").count(),
            prompt.matches("</remote-body>").count()
        );
        assert_eq!(
            prompt.matches("<review-comment data>").count(),
            prompt.matches("</review-comment data>").count()
        );
        assert!(
            prompt.contains("Do NOT merge, close, or approve the pull request."),
            "the rules block survives the bound"
        );
        assert!(prompt.ends_with("ensure `git status` is clean (everything committed).\n"));
        assert_eq!(plan.upserts[0].event.prompt, *prompt);
    }

    #[test]
    fn multibyte_remote_text_keeps_prompt_framed_and_bounded() {
        let title = "界".repeat(MAX_REVIEW_EVENT_FIELD_CHARS);
        let mut ctx = context();
        ctx.pr_title = &title;
        let body = "x\n".repeat(4096);
        let mut hostile = snapshot(thread(false, &body));
        for index in 2..=4 {
            hostile.conversation.threads[0].comments.push(PrComment {
                id: format!("C{index}"),
                author: "reviewer".into(),
                body: body.clone(),
                created_at: "2026-08-30T12:00:00Z".into(),
            });
        }
        let plan = reconcile_review_tasks(&hostile, ctx, &[]).unwrap();
        let prompt = &plan.upserts[0].prompt;
        assert!(
            prompt.len() <= MAX_REVIEW_TASK_PROMPT_CHARS,
            "{} bytes",
            prompt.len()
        );
        assert!(prompt.starts_with("You are addressing review feedback"));
        assert!(prompt.contains("Location: src/lib.rs:42"));
        assert!(prompt.contains("Do NOT merge, close, or approve the pull request."));
        assert!(prompt.ends_with("ensure `git status` is clean (everything committed).\n"));
        assert_eq!(
            prompt.matches("<remote-body>").count(),
            prompt.matches("</remote-body>").count()
        );
        assert_eq!(
            prompt.matches("<review-comment data>").count(),
            prompt.matches("</review-comment data>").count()
        );
    }

    #[test]
    fn oversized_custom_template_expansion_keeps_data_frames_balanced() {
        let template = format!(
            "{}\n{{threads}}\n{{threads}}\n{}\n",
            "p".repeat(MAX_REVIEW_TASK_PROMPT_CHARS),
            "Do NOT merge, close, or approve the pull request.",
        );
        let mut ctx = context();
        ctx.prompt_template = &template;
        let hostile = snapshot(thread(false, &"x\n".repeat(4096)));
        let plan = reconcile_review_tasks(&hostile, ctx, &[]).unwrap();
        let prompt = &plan.upserts[0].prompt;
        assert!(
            prompt.len() <= MAX_REVIEW_TASK_PROMPT_CHARS,
            "{} bytes",
            prompt.len()
        );
        assert!(prompt.contains("... task data omitted ..."));
        for (open, close) in [
            ("<remote-body>", "</remote-body>"),
            ("<review-comment data>", "</review-comment data>"),
            ("<submitted-review data>", "</submitted-review data>"),
        ] {
            assert_eq!(
                prompt.matches(open).count(),
                prompt.matches(close).count(),
                "{open} is unmatched"
            );
        }
    }

    #[test]
    fn revision_digest_is_deterministic_and_head_sensitive() {
        let snapshot = snapshot(thread(false, "body"));
        let one = reconcile_review_tasks(&snapshot, context(), &[]).unwrap();
        let two = reconcile_review_tasks(&snapshot, context(), &[]).unwrap();
        assert_eq!(
            one.upserts[0].source_revision,
            two.upserts[0].source_revision
        );
        assert!(one.upserts[0].source_revision.starts_with("sha256:"));
        let mut moved = snapshot.clone();
        moved.head_oid = "def456".into();
        let three = reconcile_review_tasks(&moved, context(), &[]).unwrap();
        assert_ne!(
            one.upserts[0].source_revision,
            three.upserts[0].source_revision
        );
    }
}
