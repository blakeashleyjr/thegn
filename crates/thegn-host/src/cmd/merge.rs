//! `thegn merge` — the agent-driven merge-queue namespace.
//!
//! Assign worktree branches to the queue (`add`) and drain them one at a time
//! (`drain`): each branch is folded onto the repo's target in the object DB, and
//! one that conflicts or fails the gate is handed to the configured headless CLI
//! agent (in the branch's own worktree) to rebase/resolve/fix, then re-attempted.
//! The batch, fold-everything-at-once path is still `thegn integrate`.

use anyhow::{Context, Result};
use rusqlite::ErrorCode;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use thegn_core::attention::MqStatus;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::outln;
use thegn_core::store::{MergeQueueEvent, MergeRetryOutcome, WorktreeAuxStore};

use thegn_core::merge_lifecycle::LifecycleEvent;

use crate::integrate::{self, AttemptOutcome};
use crate::merge_driver::{self, DriveStep, QueueItem};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Show the merge queue.
    List {
        /// Emit one JSON array instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Assign worktree branch(es) to the queue.
    Add {
        /// Worktree paths to enqueue (default: the current worktree).
        worktrees: Vec<String>,
        /// Enqueue every eligible worktree branch in this repo.
        #[arg(long)]
        all: bool,
        /// Record an override for an unsatisfied pipeline gate.
        #[arg(long, requires = "why", conflicts_with = "all")]
        admin: bool,
        /// Reason recorded on the pipeline row for the override.
        #[arg(long, value_name = "REASON", requires = "admin")]
        why: Option<String>,
    },
    /// Remove a worktree from the queue.
    Rm {
        #[command(flatten)]
        target: super::target::WorktreeTarget,
    },
    /// Empty the queue for this repo.
    Clear,
    /// Remove merged worktrees whose grace period is up (`on_landed = "expire"`).
    ///
    /// Runs automatically at startup and after each land; this is the "do it now"
    /// gesture. A merged worktree you have gone back to and edited is never
    /// swept, with or without `--force`.
    Sweep {
        /// Collect merged worktrees with a positive grace period, ignoring the remaining time.
        #[arg(long)]
        force: bool,
        /// Emit a JSON report instead of the human log.
        #[arg(long)]
        json: bool,
    },
    /// Process the queue one branch at a time (the agent autopilot).
    Drain {
        /// Enqueue every eligible branch first, then drain.
        #[arg(long)]
        all: bool,
        /// Emit a JSON summary instead of the human log.
        #[arg(long)]
        json: bool,
    },
    /// Land only a ready merge-queue row; use `thegn land` outside the queue.
    Land {
        #[command(flatten)]
        target: super::target::WorktreeTarget,
    },
    /// Re-arm a blocked branch for the next drain: back to `queued`, agent
    /// budget reset, prior failure detail cleared. The "I fixed it, try again"
    /// gesture (the panel's `r` key).
    Retry {
        #[command(flatten)]
        target: super::target::WorktreeTarget,
    },
    /// Show the merge-queue audit trail for a worktree (drain transitions and operator retry/remove/clear), newest first.
    History {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        /// How many events to show (1-200; the queue keeps at most 200 per worktree).
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Emit one JSON array instead of the human lines.
        #[arg(long)]
        json: bool,
    },
    /// Classify conflicts and print a reconcile draft that must be completed.
    ///
    /// Splits hunks into concurrent additions (the base had nothing) and
    /// restructures (both sides changed existing code). Both require a decision;
    /// an empty base alone never proves that keeping both is valid. Run it in the worktree
    /// with the conflicted merge already in progress.
    Conflicts {
        /// Issue label for the skeleton heading, e.g. `THE-32`.
        #[arg(long, default_value = "LANE")]
        issue: String,
        /// Print the counts only, not the skeleton.
        #[arg(long)]
        summary: bool,
        /// Emit JSON instead of the human output.
        #[arg(long)]
        json: bool,
        /// Resolve one item: `path:line=text`, or `path=text` for an unclassified file.
        #[arg(
            long,
            value_name = "KEY=TEXT",
            conflicts_with_all = ["summary", "json"]
        )]
        decision: Vec<String>,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    // `enabled` is checked against the REPO-resolved table, so a
    // `[workspace.<slug>] merge_queue.enabled = false` can turn the queue off for
    // one repo. Resolving needs a repo root; when there isn't one (not inside a
    // repo) fall back to the global table so the refusal message below still
    // beats a confusing "not inside a git repository" from the subcommand.
    let root = repo_root().ok();
    // THE-515: a refused (ambiguous) trusted overlay is reported as itself,
    // not as "disabled". Read/cleanup verbs keep working so the queue can
    // still be inspected and emptied; everything that gates, folds or lands
    // stops here.
    if let Some(root) = &root
        && let Some(refusal) = cfg.workspace_overlay_refusal(root)
    {
        if matches!(
            action,
            Action::List { .. }
                | Action::Rm { .. }
                | Action::Clear
                | Action::Conflicts { .. }
                | Action::History { .. }
        ) {
            thegn_core::msg::warn(&format!("{}: {refusal}", root.display()));
            if !cfg.merge_queue.enabled {
                anyhow::bail!("Merge queue disabled — set [merge_queue] enabled = true");
            }
        } else {
            anyhow::bail!("{}: {refusal}", root.display());
        }
    } else if !root
        .as_ref()
        .map(|root| cfg.repo_merge_queue(root).enabled)
        .unwrap_or(cfg.merge_queue.enabled)
    {
        // Refusal, not success: bail so the process exits non-zero — scripts/CI
        // must be able to tell "did nothing because disabled" from "did the work".
        anyhow::bail!(
            "Merge queue disabled. Set `[merge_queue]` `enabled = true` in your config to use it."
        );
    }
    match action {
        Action::List { json } => list(json),
        Action::Add {
            worktrees,
            all,
            admin,
            why,
        } => {
            let admin_why = if admin { why.as_deref() } else { None };
            add_with(cfg, worktrees, all, false, admin_why, false)
        }
        Action::Rm { target } => rm(cfg, target.get()),
        Action::Clear => clear(cfg),
        Action::Sweep { force, json } => sweep(cfg, force, json),
        Action::Drain { all, json } => drain(cfg, all, json),
        Action::Land { target } => land(cfg, target.get()),
        Action::Retry { target } => retry(target.get()),
        Action::History {
            target,
            limit,
            json,
        } => history(target.worktree, limit, json),
        Action::Conflicts {
            issue,
            summary,
            json,
            decision,
        } => conflicts(&issue, summary, json, &decision),
    }
}

/// Classify a conflicted file's UTF-8 body for `merge conflicts`.
fn inspect_conflict_body(
    body: &str,
) -> (Vec<thegn_core::merge_classify::Hunk>, Option<String>) {
    let (hunks, malformed) = thegn_core::merge_classify::classify_file_with_malformed(body);
    if malformed {
        (
            hunks,
            Some("one or more textual conflict markers are malformed or incomplete".into()),
        )
    } else if hunks.is_empty() {
        (
            hunks,
            Some(
                "no textual conflict markers (binary, rename, delete/modify, or submodule conflict)"
                    .into(),
            ),
        )
    } else {
        (hunks, None)
    }
}

/// `merge conflicts` — the mechanical half of writing a reconcile chunk.
///
/// A reconcile chunk written as generic prose is worse than none: the one used
/// for THE-32 advised "default to keeping both sides", which was right for 9 of
/// its 34 hunks and wrong for 25. Classification is computable; the decisions
/// are not, so this prints a draft, labels unsupported conflict shapes, and
/// makes its non-dispatchable state explicit.
fn conflicts(issue: &str, summary: bool, json: bool, decision_args: &[String]) -> Result<()> {
    // The CURRENT worktree, not `repo_root()`: that resolves the main checkout,
    // and a reconcile is always in flight in the lane's own linked worktree.
    let cwd = std::env::current_dir().context("`merge conflicts` needs a working directory")?;
    let root = thegn_core::util::git_out_path(&cwd, &["rev-parse", "--show-toplevel"])
        .context("`merge conflicts` must run inside a git worktree")?;
    let paths = conflicted_paths(&root)?;
    if paths.is_empty() {
        outln!("no conflicted files — is a merge actually in progress here?");
        return Ok(());
    }
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let display = crate::platform::display_git_path(&path);
        let (hunks, inspection_error) = match std::fs::read(root.join(&path)) {
            Err(error) => (
                vec![],
                Some(format!("could not read working-tree file: {error}")),
            ),
            Ok(bytes) => match std::str::from_utf8(&bytes) {
                Err(_) => (
                    vec![],
                    Some("file is not UTF-8 (binary or encoded conflict)".into()),
                ),
                Ok(body) => inspect_conflict_body(body),
            },
        };
        files.push(thegn_core::merge_classify::FileConflicts {
            path: display,
            hunks,
            inspection_error,
        });
    }
    let concurrent_add: usize = files
        .iter()
        .map(thegn_core::merge_classify::FileConflicts::concurrent_add)
        .sum();
    let restructure: usize = files
        .iter()
        .map(thegn_core::merge_classify::FileConflicts::restructure)
        .sum();
    let unclassified = files
        .iter()
        .filter(|file| file.inspection_error.is_some())
        .count();
    if json {
        let rows: Vec<_> = files
            .iter()
            .map(|f| {
                serde_json::json!({
                    "path": f.path,
                    "concurrent_add": f.concurrent_add(),
                    "restructure": f.restructure(),
                    "inspection_error": f.inspection_error,
                    "hunks": f.hunks.iter().map(|h| serde_json::json!({
                        "line": h.line,
                        "class": h.class.as_str(),
                        "ours": h.ours_hint,
                        "theirs": h.theirs_hint,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        return super::emit_json(&serde_json::json!({
            "files": rows,
            "concurrent_add": concurrent_add,
            "restructure": restructure,
            "unclassified": unclassified,
        }));
    }
    if summary {
        for f in &files {
            outln!(
                "  {:>3} concurrent-add  {:>3} rewrite  {:>3} unclassified   {:?}",
                f.concurrent_add(),
                f.restructure(),
                usize::from(f.inspection_error.is_some()),
                f.path
            );
        }
        outln!(
            "\n{concurrent_add} concurrent additions, {restructure} rewrites, {unclassified} unclassified; all require review"
        );
        return Ok(());
    }
    let decisions = parse_decisions(&files, decision_args)?;
    outln!(
        "{}",
        thegn_core::merge_classify::render_chunk(issue, &files, &decisions)
    );
    Ok(())
}

/// Parse `--decision KEY=TEXT` arguments against the conflicted items.
///
/// Paths may themselves contain `=`, so splitting at the first `=` attached
/// `cfg/a=b.toml:12=keep both` to the nonexistent key `cfg/a`. Instead the key
/// is the LONGEST known item key (`path:line` for a hunk, `path` for an
/// unclassified file) that the argument starts with, followed by `=`. An
/// argument matching no known key falls back to the first `=` so a typo still
/// reaches the chunk as an unmatched (and therefore non-READY) decision.
fn parse_decisions(
    files: &[thegn_core::merge_classify::FileConflicts],
    decision_args: &[String],
) -> Result<std::collections::BTreeMap<String, String>> {
    let known: Vec<String> = files
        .iter()
        .flat_map(|file| {
            file.hunks
                .iter()
                .map(|hunk| format!("{}:{}", file.path, hunk.line))
                .chain(file.inspection_error.is_some().then(|| file.path.clone()))
        })
        .collect();
    let mut decisions = std::collections::BTreeMap::new();
    for arg in decision_args {
        let matched = known
            .iter()
            .filter(|key| {
                arg.strip_prefix(key.as_str())
                    .is_some_and(|rest| rest.starts_with('='))
            })
            .max_by_key(|key| key.len())
            .map(|key| (key.as_str(), &arg[key.len() + 1..]));
        let (key, text) = matched
            .or_else(|| arg.split_once('='))
            .filter(|(key, text)| !key.is_empty() && !text.trim().is_empty())
            .with_context(|| format!("invalid --decision {arg:?}; expected KEY=TEXT"))?;
        decisions.insert(key.to_string(), text.to_string());
    }
    Ok(decisions)
}

/// Ask Git for raw, NUL-delimited paths. Newline parsing and Git's display
/// quoting both corrupt valid filenames, particularly on Unix where paths are
/// arbitrary byte strings. This is the blocking seam for the synchronous
/// `thegn merge conflicts` CLI action; it is never called by the compositor.
#[expect(
    clippy::disallowed_methods,
    reason = "CLI-only merge-conflict inspection blocks synchronously on its Git query"
)]
fn conflicted_paths(root: &Path) -> Result<Vec<PathBuf>> {
    let output = thegn_core::util::git_cmd(root)
        .args(["diff", "--name-only", "--diff-filter=U", "-z"])
        .output()
        .context("could not ask Git for conflicted files")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("could not list conflicted files: {}", stderr.trim());
    }
    parse_conflicted_paths(&output.stdout)
}

fn parse_conflicted_paths(stdout: &[u8]) -> Result<Vec<PathBuf>> {
    stdout
        .split(|byte| *byte == 0)
        .filter(|bytes| !bytes.is_empty())
        .map(crate::platform::os_path_from_git_bytes)
        .collect()
}

/// `merge retry [worktree]` — re-arm a held row.
///
/// Only held rows may be explicitly retried; other states are reported as
/// refusals so a completed or active row cannot be reset accidentally.
fn retry(worktree: Option<String>) -> Result<()> {
    let wt = crate::merge_ops::canonical_worktree(&super::resolve_worktree(worktree));
    let wt_s = wt.to_string_lossy().to_string();
    let db = Db::open()?;
    let outcome = db.retry_held_merge_entry(&wt_s)?;
    match retry_message(&wt_s, &outcome) {
        Ok(message) => outln!("{message}"),
        Err(message) if matches!(outcome, MergeRetryOutcome::Claimed) => {
            return Err(anyhow::anyhow!("{message}").context("thegn-refusal:merge-retry-claimed"));
        }
        Err(message) => anyhow::bail!("{message}"),
    }
    Ok(())
}

fn retry_message(
    wt: &str,
    outcome: &MergeRetryOutcome,
) -> std::result::Result<&'static str, String> {
    match outcome {
        MergeRetryOutcome::Rearmed => Ok("Re-queued for the next drain."),
        MergeRetryOutcome::NotQueued => Err(format!("{wt} is not in the merge queue.")),
        MergeRetryOutcome::NotRetryable { status } => Err(format!(
            "cannot retry a {status} row: retry re-arms deferred, gate_failed, gate_error, agent_blocked or needs_human rows"
        )),
        MergeRetryOutcome::Claimed => Err(format!(
            "{wt} is being worked by a drain; retry it after the drain finishes"
        )),
        MergeRetryOutcome::Stale => Err(format!(
            "{wt} changed while retry was being requested; refresh the merge queue and try again"
        )),
        MergeRetryOutcome::MissingTarget => Err(format!(
            "{wt} has no saved target branch; repair its merge-queue record before retrying"
        )),
    }
}

#[derive(serde::Serialize)]
struct HistoryEventJson<'a> {
    worktree: &'a str,
    operation: &'a str,
    outcome: &'a str,
    old_status: &'a str,
    new_status: Option<&'a str>,
    row_updated_at: i64,
    candidate_oid: Option<&'a str>,
    result_oid: Option<&'a str>,
    target_base_oid: Option<&'a str>,
    actor: &'a str,
    at_ms: i64,
}

fn history_json(events: &[MergeQueueEvent]) -> Vec<HistoryEventJson<'_>> {
    events
        .iter()
        .map(|event| HistoryEventJson {
            worktree: &event.worktree,
            operation: &event.operation,
            outcome: &event.outcome,
            old_status: &event.old_status,
            new_status: event.new_status.as_deref(),
            row_updated_at: event.row_updated_at,
            candidate_oid: event.candidate_oid.as_deref(),
            result_oid: event.result_oid.as_deref(),
            target_base_oid: event.target_base_oid.as_deref(),
            actor: &event.actor,
            at_ms: event.at_ms,
        })
        .collect()
}

fn history_line(event: &MergeQueueEvent) -> String {
    let when = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(event.at_ms)
        .map(|time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| event.at_ms.to_string());
    let new_status = event
        .new_status
        .as_deref()
        .map(crate::merge_sweep::safe_display)
        .unwrap_or_else(|| "-".to_owned());
    let mut oids = String::new();
    if let Some(candidate) = &event.candidate_oid {
        write!(
            oids,
            "  candidate {}",
            crate::merge_sweep::safe_display(candidate)
                .chars()
                .take(12)
                .collect::<String>()
        )
        .expect("writing to String cannot fail");
    }
    if let Some(result) = &event.result_oid {
        write!(
            oids,
            "  result {}",
            crate::merge_sweep::safe_display(result)
                .chars()
                .take(12)
                .collect::<String>()
        )
        .expect("writing to String cannot fail");
    }
    if let Some(target_base) = &event.target_base_oid {
        write!(
            oids,
            "  base {}",
            crate::merge_sweep::safe_display(target_base)
                .chars()
                .take(12)
                .collect::<String>()
        )
        .expect("writing to String cannot fail");
    }
    format!(
        "{}  {} {}  {} -> {}  by {}{}",
        crate::merge_sweep::safe_display(&when),
        crate::merge_sweep::safe_display(&event.operation),
        crate::merge_sweep::safe_display(&event.outcome),
        crate::merge_sweep::safe_display(&event.old_status),
        new_status,
        crate::merge_sweep::safe_display(&event.actor),
        oids
    )
}

fn history_limit(limit: usize) -> Result<usize> {
    let max = thegn_core::store::MERGE_QUEUE_EVENTS_PER_WORKTREE;
    if (1..=max).contains(&limit) {
        Ok(limit)
    } else {
        anyhow::bail!("--limit must be between 1 and {max}")
    }
}

fn history_empty_message(worktree: &str) -> String {
    format!(
        "No merge-queue history for {}.",
        crate::merge_sweep::safe_display(worktree)
    )
}

fn history(worktree: Option<String>, limit: usize, json: bool) -> Result<()> {
    let limit = history_limit(limit)?;
    let wt = crate::merge_ops::canonical_worktree(&super::resolve_worktree(worktree));
    let wt_s = wt.to_string_lossy().to_string();
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) if json => {
            super::emit_json(&queue_error_json(&error))?;
            return Err(error.context("merge queue unreadable"));
        }
        Err(error) => return Err(queue_error_context(error)),
    };
    let events = match db.merge_queue_events(&wt_s, limit) {
        Ok(events) => events,
        Err(error) if json => {
            super::emit_json(&queue_error_json(&error))?;
            return Err(error.context("merge queue unreadable"));
        }
        Err(error) => return Err(queue_error_context(error)),
    };
    if json {
        return super::emit_json(&history_json(&events));
    }
    if events.is_empty() {
        outln!("{}", history_empty_message(&wt_s));
        return Ok(());
    }
    for event in &events {
        outln!("  {}", history_line(event));
    }
    Ok(())
}

/// The repo root (main checkout) reachable from the cwd.
fn repo_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    integrate::main_checkout(&cwd).context("not inside a git repository")
}

/// Queue rows belonging to the current repo (the membership rule lives in
/// `merge_driver::rows_for_repo`, shared with the host's in-app drain).
fn rows_for_repo(root: &Path) -> Result<Vec<thegn_core::db::MergeQueueRow>> {
    let db = Db::open()?;
    merge_driver::rows_for_repo(&db, root)
}

pub(crate) fn queue_error_kind(err: &anyhow::Error) -> (&'static str, bool) {
    for cause in err.chain() {
        if let Some(rusqlite::Error::SqliteFailure(code, _)) =
            cause.downcast_ref::<rusqlite::Error>()
        {
            match code.code {
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => {
                    return ("queue_busy", true);
                }
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => {
                    return ("queue_corrupt", false);
                }
                _ => {}
            }
        }
        if cause.is::<thegn_core::db::MigrationAccessError>() {
            return ("queue_incompatible", false);
        }
    }
    ("queue_unavailable", false)
}

fn queue_error_hint(err: &anyhow::Error) -> &'static str {
    match queue_error_kind(err).0 {
        "queue_busy" => "database busy, retry",
        "queue_corrupt" => "database corrupt or not a SQLite database",
        "queue_incompatible" => "database incompatible: upgrade thegn",
        _ => "database unavailable",
    }
}

fn queue_error_context(err: anyhow::Error) -> anyhow::Error {
    let hint = queue_error_hint(&err);
    err.context(format!("merge queue unavailable ({hint})"))
}

/// Emit the `--json` queue error document for `error` (when `json`) and hand
/// the error back for the caller to return, so a failure never leaves a
/// `--json` invocation without its one document on stdout.
fn drain_json_error(json: bool, error: anyhow::Error) -> Result<anyhow::Error> {
    drain_json_error_to(json, error, super::emit_json)
}

fn drain_json_error_to(
    json: bool,
    error: anyhow::Error,
    emit: impl FnOnce(&serde_json::Value) -> Result<()>,
) -> Result<anyhow::Error> {
    if json {
        emit(&queue_error_json(&error))?;
    }
    Ok(error)
}

/// Return a fallible drain step's value, or emit its queue-error document
/// before returning the original error.
fn drain_checked<T>(
    json: bool,
    step: impl FnOnce() -> Result<T>,
    emit: impl FnOnce(&serde_json::Value) -> Result<()>,
) -> Result<T> {
    match step() {
        Ok(value) => Ok(value),
        Err(error) => {
            if json {
                emit(&queue_error_json(&error))?;
            }
            Err(error)
        }
    }
}

/// The drain's effective target. Refuses rather than falling back to `HEAD`:
/// drain re-stamps every queued row with this value before folding (THE-4178).
fn drain_target(mq: &thegn_core::config::MergeQueueConfig, root: &Path) -> Result<String> {
    integrate::resolve_target_checked(mq, root)
        .map_err(|error| anyhow::anyhow!("merge target unavailable: {error}"))
}

fn queue_error_json(err: &anyhow::Error) -> serde_json::Value {
    let (kind, retryable) = queue_error_kind(err);
    serde_json::json!({
        "error": {
            "kind": kind,
            "message": err.to_string(),
            "retryable": retryable,
        }
    })
}

#[derive(serde::Serialize)]
struct ListedRow<'a> {
    #[serde(flatten)]
    row: &'a thegn_core::db::MergeQueueRow,
    claim: Option<ClaimJson>,
    landed: Option<thegn_core::db_merge_landed::MergeLandedProvenance>,
    cleanup_class: Option<String>,
}

#[derive(serde::Serialize, Debug, Clone, PartialEq, Eq)]
struct ClaimJson {
    phase: String,
    generation: i64,
    lease_until_ms: Option<i64>,
    owner_hint: Option<String>,
    live: bool,
}

fn claim_json(view: Option<&thegn_core::store::MergeClaimView>, now_ms: i64) -> Option<ClaimJson> {
    let view = view.filter(|view| view.phase != "unclaimed")?;
    Some(ClaimJson {
        phase: view.phase.clone(),
        generation: view.generation,
        lease_until_ms: view.lease_until_ms,
        owner_hint: view.owner_hint.clone(),
        live: view
            .lease_until_ms
            .is_some_and(|lease_until_ms| lease_until_ms > now_ms),
    })
}

fn short_oid(oid: &str) -> String {
    crate::merge_sweep::safe_display(oid)
        .chars()
        .take(12)
        .collect()
}

fn landed_suffix(landed: Option<&thegn_core::db_merge_landed::MergeLandedProvenance>) -> String {
    let Some(landed) = landed else {
        return String::new();
    };
    if landed.source_oid.is_none() && landed.target_base_oid.is_none() {
        return String::new();
    }
    let mut parts = Vec::with_capacity(3);
    if let Some(source) = landed.source_oid.as_deref() {
        parts.push(format!("source {}", short_oid(source)));
    }
    if let Some(base) = landed.target_base_oid.as_deref() {
        parts.push(format!("base {}", short_oid(base)));
    }
    parts.push(format!("result {}", short_oid(&landed.result_oid)));
    format!("  [{}]", parts.join(", "))
}

fn claim_suffix(claim: Option<&ClaimJson>, now_ms: i64) -> String {
    let Some(claim) = claim else {
        return String::new();
    };
    let owner = terminal_row_text(claim.owner_hint.as_deref().unwrap_or("unknown owner"));
    if claim.live {
        let seconds = claim
            .lease_until_ms
            .map(|until| until.saturating_sub(now_ms) / 1000)
            .unwrap_or(0);
        format!(
            "  [claimed by {owner}, {}, lease {seconds}s left]",
            claim.phase
        )
    } else if let Some(until) = claim.lease_until_ms {
        let seconds = now_ms.saturating_sub(until) / 1000;
        format!("  [claim by {owner} expired {seconds}s ago, recoverable]")
    } else {
        format!("  [claim by {owner}, {}, lease unavailable]", claim.phase)
    }
}

fn list(json: bool) -> Result<()> {
    // Scope to the current repo (same membership rule as `drain`) so a shared
    // state DB holding several repos' queues doesn't leak other repos' rows into
    // this repo's listing — `merge` is per-repo, and `list` must match `drain`.
    let root = match repo_root() {
        Ok(root) => root,
        Err(error) => return Err(drain_json_error(json, error)?),
    };
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) if json => {
            super::emit_json(&queue_error_json(&error))?;
            return Err(error.context("merge queue unreadable"));
        }
        Err(error) => return Err(queue_error_context(error)),
    };
    let rows = match merge_driver::rows_for_repo(&db, &root) {
        Ok(rows) => rows,
        Err(error) if json => {
            super::emit_json(&queue_error_json(&error))?;
            return Err(error.context("merge queue unreadable"));
        }
        Err(error) => return Err(queue_error_context(error)),
    };
    let now_ms = thegn_core::util::now_ms();
    let mut listed = Vec::with_capacity(rows.len());
    for row in &rows {
        let view = match db.observe_merge_claim(&row.worktree) {
            Ok(view) => view,
            Err(error) if json => {
                super::emit_json(&queue_error_json(&error))?;
                return Err(error.context("merge queue unreadable"));
            }
            Err(error) => return Err(queue_error_context(error)),
        };
        let landed = if row.status == "landed" {
            match db.merge_landed_provenance(&row.worktree) {
                Ok(landed) => landed,
                Err(error) if json => {
                    super::emit_json(&queue_error_json(&error))?;
                    return Err(error.context("merge queue unreadable"));
                }
                Err(error) => return Err(queue_error_context(error)),
            }
        } else {
            None
        };
        listed.push(ListedRow {
            row,
            claim: claim_json(view.as_ref(), now_ms),
            landed,
            cleanup_class: thegn_core::merge_sweep::CleanupRetry::from_detail(
                row.error_detail.as_deref(),
            )
            .and_then(|retry| retry.class_id),
        });
    }
    if json {
        return super::emit_json(&listed);
    }
    if rows.is_empty() {
        outln!("Merge queue empty.");
        return Ok(());
    }
    for listed_row in &listed {
        outln!("{}", list_line(listed_row, now_ms, thegn_core::util::now()));
    }
    Ok(())
}

/// Untrusted queue text (conflict paths, gate/agent detail) as one inert
/// terminal row: newlines become `, ` and remaining controls are neutralised.
fn terminal_row_text(text: &str) -> String {
    thegn_core::terminal_text::display_text(&text.replace('\n', ", ")).into_owned()
}

/// One human `merge list` row. Conflict paths are arbitrary filenames and
/// `error_detail` carries gate/agent output, so neither may reach the terminal
/// raw (an ESC in either could rewrite the operator's screen).
fn list_line(listed_row: &ListedRow<'_>, now_ms: i64, now_s: i64) -> String {
    let r = listed_row.row;
    let detail_text = if let Some(code) = r.headless_hold_code() {
        r.headless_hold_reason()
            .map(|reason| format!("{} — {reason}", code.as_str()))
    } else if let Some(paths) = r.conflict_paths.as_deref() {
        Some(paths.to_string())
    } else {
        r.error_detail.as_deref().map(|detail| {
            thegn_core::merge_sweep::describe_reserved_detail(detail, now_s)
                .unwrap_or_else(|| detail.to_string())
        })
    };
    let detail = detail_text
        .map(|d| format!("  — {}", terminal_row_text(&d)))
        .unwrap_or_default();
    let claim = claim_suffix(listed_row.claim.as_ref(), now_ms);
    let landed = landed_suffix(listed_row.landed.as_ref());
    format!(
        "  {} {} → {}{detail}{claim}{landed}",
        terminal_row_text(&r.status),
        terminal_row_text(&r.branch),
        terminal_row_text(&r.target_branch)
    )
}

/// The host control endpoint + merge-scoped token injected into a sprite at
/// provision time (the `route_to_host` remote_mode). `None` on a normal on-host
/// worktree, where enqueue stays local.
fn control_endpoint_from_env() -> Option<(String, String)> {
    let url = std::env::var("THEGN_CONTROL_URL")
        .ok()
        .filter(|s| !s.is_empty())?;
    let token = std::env::var("THEGN_CONTROL_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())?;
    Some((url, token))
}

/// Enqueue on the host's daemon over the control plane. Sends the **host-canonical**
/// worktree path (`$THEGN_WORKTREE`) so the host resolves the branch in its own
/// store; the host's queue then owns the row and its drain bundle-fetches the
/// sprite's tip. A failed call surfaces the reason and does not fall back to a
/// local row.
fn add_via_host(url: &str, token: &str, worktrees: Vec<String>) -> Result<()> {
    use thegn_svc::control::client::{ControlAddr, ControlClient};
    let host_worktree = std::env::var("THEGN_WORKTREE")
        .ok()
        .filter(|s| !s.is_empty())
        .context(
            "route_to_host: $THEGN_WORKTREE is unset, so this worktree can't be identified to the host",
        )?;
    anyhow::ensure!(
        worktrees.is_empty() || (worktrees.len() == 1 && worktrees.first() == Some(&host_worktree)),
        "route_to_host accepts only this provisioned worktree ({host_worktree}); omit the path argument"
    );
    let targets = [host_worktree];
    let client = ControlClient::new(ControlAddr::HttpOrigin {
        origin: url.to_string(),
        token: token.to_string(),
    });
    let rt = tokio::runtime::Runtime::new().context("tokio runtime for route-to-host enqueue")?;
    for wt in &targets {
        match rt.block_on(client.merge_add(wt)) {
            Ok(_) => outln!("  + queued {wt} on host"),
            Err(e) => {
                outln!("  ✗ route-to-host enqueue failed for {wt}: {e}");
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Select the authority model from the repo-resolved config whenever the
/// in-sandbox clone can identify its repository. Provisioning uses that same
/// layer; consulting only the raw global table here would invert a trusted
/// `[workspace.<slug>.merge_queue] remote_mode` override. If the current
/// directory no longer resolves but a provisioned return credential exists,
/// the credential is the fail-closed evidence that provisioning selected the
/// host authority model.
fn effective_remote_mode(
    cfg: &Config,
    current_repo: Option<&Path>,
    has_return_credential: bool,
) -> thegn_core::config::MergeRemoteMode {
    current_repo.map_or_else(
        || {
            if has_return_credential {
                thegn_core::config::MergeRemoteMode::RouteToHost
            } else {
                cfg.merge_queue.remote_mode
            }
        },
        |root| cfg.repo_merge_queue(root).remote_mode,
    )
}

/// `add`, with its human output suppressible so `drain --all --json` can enqueue
/// without printing prose ahead of the single JSON document.
#[cfg(test)]
fn add_quiet(cfg: &Config, worktrees: Vec<String>, all: bool, quiet: bool) -> Result<()> {
    add_with(cfg, worktrees, all, quiet, None, false)
}

/// Drain's `--all` pre-enqueue. Unlike explicit `merge add --all`, this sets
/// `skip_legacy` so existing identity-less rows stay held until an explicit
/// `thegn merge add` re-enqueues them.
fn add_for_drain(cfg: &Config, quiet: bool) -> Result<()> {
    add_with(cfg, Vec::new(), true, quiet, None, true)
}

/// Worktrees whose existing queue row has no enqueue identity (legacy rows).
/// One indexed primary-key lookup, so the drain can check each candidate right
/// before enqueueing without re-scanning the queue or trusting a stale snapshot.
fn legacy_row_queued(db: &Db, worktree: &str) -> Result<bool> {
    #[cfg(test)]
    LEGACY_ROW_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    db.merge_queue_row_is_legacy(worktree)
}

#[cfg(test)]
static LEGACY_ROW_CHECKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn reset_legacy_row_checks() {
    LEGACY_ROW_CHECKS.store(0, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
fn legacy_row_checks() -> usize {
    LEGACY_ROW_CHECKS.load(std::sync::atomic::Ordering::SeqCst)
}

struct DrainEnqueueContext<'a> {
    db: &'a Db,
    mq: &'a thegn_core::config::MergeQueueConfig,
    root: &'a Path,
    target: &'a str,
    admin_why: Option<&'a str>,
    quiet: bool,
    skip_legacy: bool,
}

/// Enqueue each candidate through the drain path, re-checking the legacy-row
/// predicate per candidate so a row created while earlier candidates enqueue is
/// still left held. `before_candidate` is the deterministic test seam.
fn enqueue_drain_candidates<'a>(
    ctx: &DrainEnqueueContext<'_>,
    candidates: impl IntoIterator<Item = (&'a String, &'a String)>,
    mut before_candidate: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let mut refused = 0usize;
    let mut refusal_details = Vec::new();
    for (branch, wt) in candidates {
        before_candidate(wt)?;
        if ctx.skip_legacy && legacy_row_queued(ctx.db, wt)? {
            continue;
        }
        match crate::merge_ops::enqueue_bound_local_with(
            ctx.db,
            wt,
            branch,
            ctx.target,
            ctx.admin_why,
        ) {
            Ok(()) => {
                crate::merge_lifecycle::apply(
                    ctx.mq,
                    ctx.db,
                    ctx.root,
                    wt,
                    branch,
                    LifecycleEvent::Enqueued,
                );
                if !ctx.quiet {
                    outln!("  + queued {branch}");
                }
            }
            Err(error)
                if error
                    .downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                    .is_some() =>
            {
                refused += 1;
                refusal_details.push(format!("{branch}: {error}"));
                if !ctx.quiet {
                    outln!("  ! refused {branch}: {error}");
                }
            }
            Err(error) => return Err(error),
        }
    }
    if refused > 0 {
        return Err(crate::merge_ops::PipelineWorktreeRefusals {
            details: refusal_details,
        }
        .into());
    }
    Ok(())
}

fn add_with(
    cfg: &Config,
    worktrees: Vec<String>,
    all: bool,
    quiet: bool,
    admin_why: Option<&str>,
    skip_legacy: bool,
) -> Result<()> {
    // route_to_host: a provisioned sprite (host control endpoint + token in its
    // env) sends the enqueue to the host's daemon so the host's queue owns the
    // row. `--all` enumerates local branches, so it stays on the local path.
    if !all {
        let endpoint = control_endpoint_from_env();
        let current_repo = repo_root().ok();
        let mode = effective_remote_mode(cfg, current_repo.as_deref(), endpoint.is_some());
        if mode == thegn_core::config::MergeRemoteMode::RouteToHost
            && let Some((url, token)) = endpoint
        {
            return add_via_host(&url, &token, worktrees);
        }
        if mode == thegn_core::config::MergeRemoteMode::RouteToHost
            && std::env::var("THEGN_REMOTE_ENV").as_deref() == Ok("1")
        {
            anyhow::bail!(
                "route_to_host credential is missing: the host had no live `thegn serve` endpoint with a tls-terminated or tunnel topology when this environment was opened, so none was installed. Start `thegn serve` on the host, then reopen this worktree to install the credential and retry; no local queue row was created"
            );
        }
    }
    let db = Db::open()?;

    if all {
        // `--all` enumerates the CWD's repo, so it needs a repo root. An
        // explicit path argument does not — it resolves its own root — and
        // demanding one here made `merge add <path>` from outside a repo fail
        // with "not inside a git repository", pointing at the wrong thing.
        let root = repo_root()?;
        let mq = &cfg.repo_merge_queue(&root);
        let target = drain_target(mq, &root)?;
        let cands =integrate::candidate_branches(mq, &root, &target)?;
        for s in &cands.skipped_dirty {
            if !quiet {
                outln!(
                    "  • skipped {s} (dirty — set [merge_queue] snapshot_dirty = true to queue it)"
                );
            }
        }
        let ctx = DrainEnqueueContext {
            db: &db,
            mq,
            root: root.as_path(),
            target: target.as_str(),
            admin_why,
            quiet,
            skip_legacy,
        };
        enqueue_drain_candidates(&ctx, &cands.worktrees, |_| Ok(()))?;
        return Ok(());
    }

    let paths = if worktrees.is_empty() {
        vec![super::resolve_worktree(None)]
    } else {
        worktrees.iter().map(PathBuf::from).collect()
    };
    let mut refusal_details = Vec::new();
    for wt in paths {
        match crate::merge_ops::enqueue_worktree_with(cfg, &db, &wt, admin_why) {
            Ok(msg) => {
                let mark = if msg.starts_with("skipped") {
                    "•"
                } else {
                    "+"
                };
                if !quiet {
                    outln!("  {mark} {msg}");
                }
            }
            Err(error)
                if error
                    .downcast_ref::<thegn_core::pipeline_merge_admission::PipelineMergeRefused>()
                    .is_some() =>
            {
                let wt_name = wt.to_string_lossy();
                refusal_details.push(format!("{wt_name}: {error}"));
                if !quiet {
                    outln!("  ! refused {wt_name}: {error}");
                }
            }
            Err(error) => return Err(error),
        }
    }
    if !refusal_details.is_empty() {
        return Err(crate::merge_ops::PipelineWorktreeRefusals {
            details: refusal_details,
        }
        .into());
    }
    Ok(())
}

fn rm(cfg: &Config, worktree: Option<String>) -> Result<()> {
    let db = Db::open()?;
    rm_in(cfg, &db, worktree)
}

fn rm_in(cfg: &Config, db: &Db, worktree: Option<String>) -> Result<()> {
    let explicit = worktree.is_some();
    let resolved = super::resolve_worktree(worktree);
    let queue = db.list_merge_queue()?;
    // An explicitly supplied path that is itself a stored queue key (a remote
    // row, or a legacy non-canonical row) is removed as stored: canonicalizing
    // it could miss the row, or delete a different row's canonical key.
    let literal = resolved.to_string_lossy().into_owned();
    let stored = explicit && queue.iter().any(|r| r.worktree == literal);
    // Otherwise use the same normalization the enqueue used, or the row won't
    // be found.
    let wt = if stored {
        resolved
    } else {
        crate::merge_ops::canonical_worktree(&resolved)
    };
    let wt_s = wt.to_string_lossy().to_string();
    // Check membership before deleting so "not queued" is a distinct, non-zero
    // outcome — otherwise `rm` reports success (exit 0) even when it removed
    // nothing, which scripting/CI can't distinguish from a real removal.
    let was_queued = queue.iter().any(|r| r.worktree == wt_s);
    // Dequeue AND un-file from the lifecycle folder, so `rm` doesn't strand the
    // worktree in "Merging"/"Needs attention" (the sidebar/queue de-sync).
    let dequeued = if stored {
        crate::merge_ops::dequeue_stored_row(cfg, db, &wt_s)
    } else {
        crate::merge_ops::dequeue_worktree(cfg, db, &wt)
    };
    if let Err(error) = dequeued {
        if error
            .chain()
            .any(|cause| cause.is::<thegn_core::store::MergeClaimActive>())
        {
            return Err(anyhow::anyhow!("{}", rm_claimed_message(&wt_s))
                .context("thegn-refusal:merge-remove-claimed"));
        }
        return Err(error);
    }
    if !was_queued {
        anyhow::bail!("{wt_s} was not in the queue.");
    }
    outln!("Removed from queue.");
    Ok(())
}

fn clear(cfg: &Config) -> Result<()> {
    let root = repo_root()?;
    let db = Db::open().map_err(queue_error_context)?;
    let n = crate::merge_ops::clear_repo(cfg, &db, &root).map_err(clear_error_context)?;
    outln!("Queue cleared ({n} removed).");
    Ok(())
}

fn clear_error_context(err: anyhow::Error) -> anyhow::Error {
    if err
        .downcast_ref::<crate::merge_ops::ClearKeptClaimed>()
        .is_some()
        || err
            .downcast_ref::<crate::merge_ops::ClearPartialFailure>()
            .is_some()
    {
        err
    } else {
        queue_error_context(err)
    }
}

fn rm_claimed_message(wt: &str) -> String {
    format!("{wt} is being worked by a drain; remove it after the drain finishes")
}

fn sweep_discard_reason(
    branch: &str,
    discarded_build: &std::collections::HashSet<String>,
    discarded_tool: &std::collections::HashSet<String>,
) -> &'static str {
    match (
        discarded_build.contains(branch),
        discarded_tool.contains(branch),
    ) {
        (true, true) => " (discarded build and seeded tool state)",
        (true, false) => " (discarded build state)",
        (false, true) => " (discarded seeded tool state)",
        (false, false) => "",
    }
}

struct SweepDiscardIndex {
    build: std::collections::HashSet<String>,
    tool: std::collections::HashSet<String>,
}

impl SweepDiscardIndex {
    fn new(discarded_build_state: &[String], discarded_tool_state: &[String]) -> Self {
        #[cfg(test)]
        SWEEP_INDEX_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            build: discarded_build_state.iter().cloned().collect(),
            tool: discarded_tool_state.iter().cloned().collect(),
        }
    }

    fn reason(&self, branch: &str) -> &'static str {
        #[cfg(test)]
        SWEEP_LOOKUPS.fetch_add(2, std::sync::atomic::Ordering::Relaxed);
        sweep_discard_reason(branch, &self.build, &self.tool)
    }
}

fn sweep_discard_labels<'a>(
    collected: &'a [String],
    discarded_build_state: &[String],
    discarded_tool_state: &[String],
) -> Vec<(&'a str, &'static str)> {
    let index = SweepDiscardIndex::new(discarded_build_state, discarded_tool_state);
    collected
        .iter()
        .map(|branch| (branch.as_str(), index.reason(branch)))
        .collect()
}

#[cfg(test)]
static SWEEP_INDEX_BUILDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
static SWEEP_LOOKUPS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// `merge sweep [--force] [--json]` — collect merged worktrees past their grace period.
fn sweep(cfg: &Config, force: bool, json: bool) -> Result<()> {
    let root = repo_root()?;
    let mq = cfg.repo_merge_queue(&root);
    // Say why nothing happened rather than printing a bare zero: under any other
    // `on_landed` there is no grace period for a sweep to end, and a silent no-op
    // reads as "there was nothing merged", which is a different fact.
    if mq.on_landed != thegn_core::config::OnLanded::Expire {
        if json {
            let mut doc =
                crate::merge_sweep::sweep_json(&crate::merge_sweep::SweepReport::default());
            doc["skipped"] = serde_json::json!({
                "reason": "on_landed",
                "on_landed": mq.on_landed.as_str(),
            });
            return super::emit_json(&doc);
        }
        outln!(
            "Nothing to sweep: [merge_queue] on_landed = \"{}\", so merged worktrees are not held for a grace period.",
            mq.on_landed.as_str()
        );
        return Ok(());
    }
    // `merged_ttl_secs = 0` keeps merged worktrees indefinitely (like `move`),
    // so `--force` has nothing to end either; say so instead of an empty sweep.
    if mq.merged_ttl_secs == 0 {
        if json {
            let mut doc =
                crate::merge_sweep::sweep_json(&crate::merge_sweep::SweepReport::default());
            doc["skipped"] = serde_json::json!({
                "reason": "merged_ttl_secs",
                "merged_ttl_secs": 0,
            });
            return super::emit_json(&doc);
        }
        outln!(
            "Nothing to sweep: [merge_queue] merged_ttl_secs = 0, so merged worktrees are kept indefinitely."
        );
        return Ok(());
    }
    let report = crate::merge_sweep::sweep(cfg, &root, force);
    if json {
        super::emit_json(&crate::merge_sweep::sweep_json(&report))?;
    } else {
        use crate::merge_sweep::safe_display;
        let labels = sweep_discard_labels(
            &report.collected,
            &report.discarded_build_state,
            &report.discarded_tool_state,
        );
        for (branch, reason) in labels {
            outln!("  ⌫ swept {}{}", safe_display(branch), reason);
        }
        for (branch, errors) in &report.collected_partial {
            outln!(
                "  ⌫ swept {} (incomplete: {})",
                safe_display(branch),
                safe_display(&errors.join("; "))
            );
        }
        for branch in &report.held_branches {
            outln!(
                "  • worktree previously collected; branch {} and queue evidence retained for explicit cleanup (THE-596)",
                safe_display(branch)
            );
        }
        for (branch, reason) in &report.informational {
            outln!(
                "  • left {} untouched — {}",
                safe_display(branch),
                safe_display(reason)
            );
        }
        for b in &report.kept_dirty {
            outln!("  • kept {} — edited since landing", safe_display(b));
        }
        for b in &report.kept_changed {
            outln!("  • kept {} — changed during cleanup", safe_display(b));
        }
        for kept in &report.kept {
            outln!(
                "  • kept {} — {}",
                safe_display(&kept.branch),
                safe_display(&kept.reason)
            );
        }
        for error in &report.bookkeeping_errors {
            outln!("  ! cleanup bookkeeping: {}", safe_display(error));
        }
        if report.is_empty() {
            outln!("Nothing to sweep.");
        } else {
            outln!(
                "Swept {} merged worktree(s).",
                report.collected.len() + report.collected_partial.len()
            );
        }
    }
    if report.is_incomplete() {
        anyhow::bail!(
            "merge sweep incomplete: {} refused, {} changed during cleanup, {} partial, {} bookkeeping error(s)",
            report.kept.len(),
            report.kept_changed.len(),
            report.collected_partial.len(),
            report.bookkeeping_errors.len()
        );
    }
    Ok(())
}

/// The drain warning for a queued worktree whose effective env is a provider env.
fn provider_row_warning(branch: &str, worktree: &str, env: &str, sandbox: &str) -> String {
    let sanitize = |value: &str| {
        value
            .chars()
            .filter(|character| !character.is_control())
            .take(120)
            .collect::<String>()
    };
    format!(
        "{} ({}) runs on provider env {} (sandbox {}): commits made inside the sandbox are not in this drain until pulled (thegn env pull, or thegn land, which pulls first)",
        sanitize(branch),
        sanitize(worktree),
        sanitize(env),
        sanitize(sandbox),
    )
}

fn drain(cfg: &Config, all: bool, json: bool) -> Result<()> {
    let root = drain_checked(json, repo_root, super::emit_json)?;
    let mq = &cfg.repo_merge_queue(&root);
    if std::env::var_os(crate::gate_sandbox::REQUIRE_SEALED_ENV).is_some()
        && (!mq.gate_on || mq.gate_command.trim().is_empty())
    {
        let error = anyhow::anyhow!(
            "this unattended land requires the sealed merge gate, but [merge_queue] gate_on is off or gate_command is empty for this repo"
        );
        if json {
            super::emit_json(&queue_error_json(&error))?;
        }
        return Err(error);
    }
    // `push` mode drains this clone locally and pushes to origin, so it skips the
    // remote-target guard; `route_to_host` keeps the fold on the target host.
    let push_mode = mq.remote_mode == thegn_core::config::MergeRemoteMode::Push;
    {
        let db = match Db::open().context("remote-target guard database unavailable") {
            Ok(db) => db,
            Err(error) if json => {
                super::emit_json(&queue_error_json(&error))?;
                return Err(error);
            }
            Err(error) => return Err(queue_error_context(error)),
        };
        let guard = match crate::merge_ops::target_guard_for_mode(&db, &root, push_mode) {
            Ok(guard) => guard,
            Err(error) if json => {
                super::emit_json(&queue_error_json(&error))?;
                return Err(error);
            }
            Err(error) => return Err(queue_error_context(error)),
        };
        if let Some(msg) = guard {
            // Guard refusal: bail so the exit code is non-zero for scripting/CI.
            let error = anyhow::anyhow!("{msg}");
            return Err(drain_checked(json, || Err(error), super::emit_json)?);
        }
    }
    // Resolve before `--all` enqueues or any row is re-stamped: a failed probe
    // must not write `HEAD` into the queue (THE-4178).
    let target = drain_checked(json, || drain_target(mq, &root), super::emit_json)?;
    // `--json` means EXACTLY one document on stdout (see `cmd::emit_json`), so
    // every human line below is suppressed under it — including the enqueue
    // chatter from `--all`, the banner, per-branch progress, and the push
    // footer. Previously all of those printed regardless, so `--json` emitted a
    // stream of prose with one JSON object somewhere in the middle.
    let mut add_refusal_warning = None;
    if all {
        add_refusal_warning = match crate::merge_ops::drain_add_result(add_for_drain(cfg, json)) {
            Ok(warning) => warning,
            Err(error) => return Err(drain_checked(json, || Err(error), super::emit_json)?),
        };
    }
    let had_add_refusals = add_refusal_warning.is_some();
    let rows = match rows_for_repo(&root) {
        Ok(rows) => rows,
        Err(error) if json => {
            return Err(drain_checked(
                json,
                || Err(error.context("merge queue unreadable")),
                super::emit_json,
            )?);
        }
        Err(error) => return Err(queue_error_context(error)),
    };
    let items: Vec<QueueItem> = rows
        .into_iter()
        // Only settled-good rows are excluded. `gate_failed`/`gate_error`/
        // `deferred`/`needs_human` are all retried by a plain drain — an
        // environment failure especially, since it may simply be fixed by now.
        .filter(|r| r.status != "landed" && r.status != "ready")
        .map(|r| QueueItem {
            worktree: r.worktree,
            branch: r.branch,
            location: r.location,
        })
        .collect();
    let provider_warnings: Vec<String> = items
        .iter()
        .filter_map(
            |item| match crate::provision_gate::provider_target(cfg, &item.worktree) {
                Ok(Some((env, sandbox))) => Some(provider_row_warning(
                    &item.branch,
                    &item.worktree,
                    &env,
                    &sandbox,
                )),
                Ok(None) => None,
                Err(error) => {
                    tracing::debug!(
                        target: "thegn::merge",
                        worktree = %item.worktree,
                        error = %format!("{error:#}"),
                        "provider target resolution failed for merge drain"
                    );
                    None
                }
            },
        )
        .collect();
    if items.is_empty() {
        // The empty path is the one a cron/CI loop hits most often, so it must
        // honour `--json` like every other path rather than printing prose.
        if let Some(warning) = add_refusal_warning {
            if json {
                let mut out = merge_driver::DriveOutcome::default();
                out.warnings.push(warning);
                super::emit_json(&drain_json(&target, &out, None))?;
            } else {
                outln!("Warning: {warning}");
                outln!("Nothing to drain.");
            }
            anyhow::bail!("merge drain completed with pipeline worktree refusals");
        }
        if json {
            return super::emit_json(&drain_json(
                &target,
                &merge_driver::DriveOutcome::default(),
                None,
            ));
        }
        outln!("Nothing to drain.");
        return Ok(());
    }
    if !json {
        outln!(
            "Draining {} branch(es) into {target}{}…",
            items.len(),
            match (mq.gate_on, mq.gate_command.trim().is_empty()) {
                (true, false) => format!(" (gate: {})", mq.gate_command),
                _ => " (no gate — branches will be held unless a trusted attestation matches)"
                    .to_string(),
            }
        );
        for warning in &provider_warnings {
            outln!("Warning: {warning}");
        }
    }

    // `--json` promises exactly one document per invocation, so these late
    // failures route through the same error document as the earlier DB paths.
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) => return Err(drain_checked(json, || Err(error), super::emit_json)?),
    };
    // The run's effective target may differ from the one frozen on each row at
    // enqueue time (e.g. under `--set merge_queue.target_branch=…`), which is
    // why `merge list` used to keep showing the stale value. Re-stamp it.
    let mut held_branches = Vec::new();
    let mut drain_items = Vec::with_capacity(items.len());
    for it in items {
        if let Err(error) = db.set_merge_target(&it.worktree, &target) {
            let active_error = error
                .chain()
                .any(|cause| cause.is::<thegn_core::store::MergeClaimActive>());
            let observed = if active_error {
                match db.observe_merge_claim(&it.worktree) {
                    Ok(observed) => Some(observed),
                    Err(error) => {
                        return Err(drain_checked(json, || Err(error), super::emit_json)?);
                    }
                }
            } else {
                None
            };
            match merge_driver::target_stamp_action(
                active_error,
                observed.as_ref().and_then(Option::as_ref),
                thegn_core::util::now_ms(),
            ) {
                merge_driver::TargetStampAction::SkipHeld => {
                    held_branches.push(it.branch.clone());
                    continue;
                }
                merge_driver::TargetStampAction::RetryWithoutStamp => {
                    drain_items.push(it);
                    continue;
                }
                merge_driver::TargetStampAction::Fail => {}
            }
            if json {
                super::emit_json(&serde_json::json!({
                    "error": {
                        "kind": "queue_persistence_failed",
                        "worktree": it.worktree,
                        "message": error.to_string()
                    }
                }))?;
            }
            return Err(error);
        }
        drain_items.push(it);
    }
    let mut steps = Vec::new();
    let guard = crate::platform::InterruptGuard::install();
    let _scope = crate::fold_cancel::scope(move || guard.fired());
    let out = merge_driver::drive_queue(mq, cfg, &root, &db, drain_items, |step: &DriveStep| {
        if !crate::merge_notify::collect_step(&mut steps, step, json) {
            return;
        }
        // Only the settled transitions are worth a CLI line; folding/agent_running
        // are transient and would just be noise before the outcome.
        match MqStatus::parse(step.status) {
            Some(status) => {
                if let Some(line) = progress_line(status, step.branch, step.detail) {
                    outln!("{line}");
                }
            }
            None => outln!("  ? {} unknown queue status '{}'", step.branch, step.status),
        }
    });
    let mut out = out;
    if json {
        out.warnings.extend(provider_warnings);
    }
    out.warnings.extend(
        held_branches
            .into_iter()
            .map(|branch| format!("{branch}: claimed by another drain; target update skipped")),
    );
    if let Some(warning) = add_refusal_warning {
        out.warnings.push(warning);
    }
    crate::merge_notify::record_cli_drain(cfg, &db, &steps, &out);

    // push mode: converge by pushing the advanced target to origin. Done before
    // emitting JSON so its result can ride inside the single document.
    let mut push_err: Option<anyhow::Error> = None;
    let mut pushed = false;
    if push_mode && !out.landed.is_empty() {
        match crate::merge_ops::push_target(&root, &target) {
            Ok(()) => {
                pushed = true;
                if !json {
                    outln!("Pushed {target} to origin.");
                }
            }
            Err(e) => {
                if !json {
                    outln!("Push failed — {target} advanced locally but NOT on origin: {e}");
                }
                push_err = Some(e);
            }
        }
    }

    if json {
        // `deferred` also includes conflicts and unreachable worktrees, while
        // `gate_error` means the gate never produced a verdict. Only mark
        // isolation when this drain actually has a gate result.
        let isolated = gate_result_isolated(mq.gate_on, &mq.gate_command, mq.gate_sandbox, &out);
        let mut doc = drain_json(&target, &out, isolated);
        if push_mode {
            doc["pushed"] = serde_json::json!(pushed);
        }
        super::emit_json(&doc)?;
    } else {
        // Before the tally: a configured-but-unresolvable agent silently turns
        // the drain into "defer everything", which otherwise looks like a queue
        // that simply had nothing to fix.
        for w in &out.warnings {
            outln!("Warning: {w}");
        }
        for error in &out.persistence_errors {
            outln!("Queue state unavailable: {error}");
        }
        for failure in &out.bookkeeping_failed {
            outln!(
                "Ref advanced, bookkeeping failed: {} {} {} → {}. Verify the target ref and rerun `thegn merge drain` to reconcile.",
                failure.branch,
                failure.target,
                failure.old_oid,
                failure.new_oid
            );
        }
        outln!(
            "Done: {} landed, {} ready, {} deferred, {} agent-blocked, {} ungated, {} need a human.",
            out.landed.len(),
            out.ready.len(),
            out.deferred.len(),
            out.agent_blocked.len(),
            out.gate_error.len(),
            out.needs_human.len()
        );
        integrate::report_resyncs(&target, &out.resyncs);
        if !out.gate_error.is_empty() {
            outln!(
                "Note: {} branch(es) were never judged — the gate could not run. \
                 That is an environment failure, not a verdict about the code.",
                out.gate_error.len()
            );
        }
        for verdict in &out.gate_verdicts {
            outln!("{}", gate_verdict_summary(verdict));
        }
    }
    if let Some(e) = push_err {
        return Err(e);
    }
    if !out.persistence_errors.is_empty() || !out.bookkeeping_failed.is_empty() {
        anyhow::bail!("merge drain partially completed; see the structured outcome above");
    }
    if had_add_refusals {
        anyhow::bail!("merge drain completed with pipeline worktree refusals");
    }
    Ok(())
}

/// The `drain --json` document. One shape for every exit path, including the
/// empty queue — scripts must not have to special-case the common no-op.
fn drain_json(
    target: &str,
    out: &merge_driver::DriveOutcome,
    isolated: Option<bool>,
) -> serde_json::Value {
    serde_json::json!({
        "target": target,
        "isolated": isolated,
        "landed": out.landed,
        "ready": out.ready,
        "deferred": out.deferred,
        "agent_blocked": out.agent_blocked,
        // The gate could not RUN for these — reported apart from `deferred` so a
        // script never reads "the branch is bad" out of "the gate is missing".
        "gate_error": out.gate_error,
        "gate_verdicts": out.gate_verdicts.iter().map(|verdict| serde_json::json!({
            "branch": verdict.branch,
            "verdict": verdict.verdict,
            "phase": verdict.phase,
            "class": verdict.class,
            "reason": verdict.reason,
        })).collect::<Vec<_>>(),
        "needs_human": out.needs_human,
        // Non-fatal setup problems (e.g. `agent` naming no configured entry), so
        // a scripted drain can tell "nothing to fix" from "couldn't fix".
        "warnings": out.warnings,
        "persistence_errors": out.persistence_errors,
        "bookkeeping_failed": out.bookkeeping_failed.iter().map(|failure| serde_json::json!({
            "branch": failure.branch,
            "target": failure.target,
            "old_oid": failure.old_oid,
            "new_oid": failure.new_oid,
            "error": failure.error,
            "recovery": format!("verify {} at {}; rerun `thegn merge drain` to reconcile the queue row", failure.target, failure.new_oid),
        })).collect::<Vec<_>>(),
        // Live checkouts of the target the fold could not fast-forward. A script
        // that lands into a checked-out branch needs to know its working tree is
        // now stale — silence here is what made this dangerous.
        "stale_checkouts": out
            .resyncs
            .iter()
            .filter(|r| !matches!(r.outcome, thegn_core::util::ResyncOutcome::Healed))
            .map(|r| {
                serde_json::json!({
                    "path": r.path.to_string_lossy(),
                    "fix": r.manual_fix(),
                })
            })
            .collect::<Vec<_>>(),
        "counts": {
            "landed": out.landed.len(),
            "ready": out.ready.len(),
            "deferred": out.deferred.len(),
            "agent_blocked": out.agent_blocked.len(),
            "gate_error": out.gate_error.len(),
            "needs_human": out.needs_human.len(),
            "persistence_errors": out.persistence_errors.len(),
            "bookkeeping_failed": out.bookkeeping_failed.len(),
        },
    })
}

fn gate_verdict_summary(verdict: &merge_driver::GateVerdictReport) -> String {
    format!(
        "  {}: {}/{} — {}",
        terminal_row_text(&verdict.branch),
        terminal_row_text(&verdict.phase),
        terminal_row_text(&verdict.class),
        terminal_row_text(&verdict.reason)
    )
}

fn gate_result_isolated(
    gate_on: bool,
    gate_command: &str,
    gate_sandbox: thegn_core::config::GateSandbox,
    out: &merge_driver::DriveOutcome,
) -> Option<bool> {
    let gate_configured = gate_on && !gate_command.trim().is_empty();
    let gate_result = gate_configured
        && (!out.ready.is_empty()
            || out
                .gate_verdicts
                .iter()
                .any(|verdict| verdict.verdict == "failed")
            || !out.landed.is_empty());
    gate_result.then_some(integrate::gate_isolated(gate_sandbox))
}

/// First line of a multi-line status detail (the rest is the retained gate log).
fn first_line(detail: &str) -> &str {
    detail.lines().next().unwrap_or(detail)
}

fn progress_line(status: MqStatus, branch: &str, detail: &str) -> Option<String> {
    progress_line_with(status, branch, detail, terminal_row_text)
}

fn progress_line_with(
    status: MqStatus,
    branch: &str,
    detail: &str,
    sanitize: impl Fn(&str) -> String,
) -> Option<String> {
    // `detail` is gate/agent output; keep only the text each status prints
    // terminal-inert. Held statuses (Deferred, GateFailed, GateError,
    // AgentBlocked, NeedsHuman) print just the first line, and
    // queued/folding/verifying print nothing at all, so never sanitise the
    // full (possibly large gate-log) detail for them. Landed, Ready and
    // AgentRunning print the full detail.
    Some(match status {
        MqStatus::Landed => format!(
            "  ✓ landed {} ({})",
            sanitize(branch),
            sanitize(detail)
        ),
        MqStatus::Ready => format!(
            "  ◆ ready  {} ({})",
            sanitize(branch),
            sanitize(detail)
        ),
        MqStatus::Deferred | MqStatus::GateFailed => format!(
            "  ✗ {} deferred — {}",
            sanitize(branch),
            sanitize(first_line(detail))
        ),
        // Not a verdict about the branch — worded so it can't be misread.
        MqStatus::GateError => format!(
            "  ! {} was NOT gated — {}",
            sanitize(branch),
            sanitize(first_line(detail))
        ),
        MqStatus::AgentBlocked => format!(
            "  ! {} agent dispatch blocked by environment/isolation policy — {}",
            sanitize(branch),
            sanitize(first_line(detail))
        ),
        MqStatus::NeedsHuman => format!(
            "  ⚑ {} needs a human — {}",
            sanitize(branch),
            sanitize(first_line(detail))
        ),
        MqStatus::AgentRunning => format!(
            "  … {} — {}",
            sanitize(branch),
            sanitize(detail)
        ),
        MqStatus::Queued | MqStatus::Folding | MqStatus::Verifying => return None,
    })
}

fn land(cfg: &Config, worktree: Option<String>) -> Result<()> {
    let wt = crate::merge_ops::canonical_worktree(&super::resolve_worktree(worktree));
    let wt_s = wt.to_string_lossy().to_string();
    let root = integrate::main_checkout(&wt).context("not inside a git repository")?;
    let mq = cfg.repo_merge_queue(&root);
    let gate_untrusted = mq.gate_on
        && !mq.gate_command.trim().is_empty()
        && !integrate::gate_isolated(mq.gate_sandbox);
    let guard_db = Db::open().context("remote-target guard database unavailable")?;
    if let Some(msg) = crate::merge_ops::remote_target_guard(&guard_db, &root)? {
        // Guard refusal: bail so the exit code is non-zero for scripting/CI.
        anyhow::bail!("{msg}");
    }
    let admission = crate::merge_ops::ready_land_precheck(&guard_db, &wt_s)?;
    let guard = crate::platform::InterruptGuard::install();
    let _scope = crate::fold_cancel::scope(move || guard.fired());
    // Share the fold/gate/CAS core with `thegn land`; this queue-aware path
    // additionally records the outcome on the worktree's merge-queue row.
    let pulled = super::land::land_branch_pinned_pulled(cfg, &wt, Some(&admission.candidate_oid))?;
    for note in &pulled.notes {
        outln!("{note}");
    }
    let super::land::PulledLand {
        branch,
        target,
        outcome,
        ..
    } = pulled;
    let db = Db::open()?;
    // Apply the sidebar-folder lifecycle for this worktree once we know its fate.
    let lifecycle = |event: LifecycleEvent| {
        if let Some(root) = integrate::main_checkout(&wt) {
            crate::merge_lifecycle::apply(
                &cfg.repo_merge_queue(&root),
                &db,
                &root,
                &wt_s,
                &branch,
                event,
            );
        }
    };
    // A failed land still records its fate (DB + lifecycle) below, but must exit
    // non-zero afterward so scripting/CI sees the failure rather than a clean 0.
    let mut failure: Option<String> = None;
    match outcome {
        AttemptOutcome::Landed {
            commit,
            old_oid,
            resyncs,
        } => {
            if let Err(error) = crate::merge_ops::record_ready_land(
                &db,
                &admission,
                &crate::merge_ops::ReadyLandRecord {
                    branch: &branch,
                    repo_root: &root,
                    target_branch: &target,
                    result_oid: &commit,
                    up_to_date: false,
                },
            ) {
                anyhow::bail!(
                    "ref advanced, bookkeeping failed: target {target}, old OID {old_oid}, new OID {commit}; verify the target ref and rerun `thegn merge drain` to reconcile. DB error: {error}"
                );
            }
            crate::merge_lifecycle::apply_landed(
                &cfg.repo_merge_queue(&root),
                &db,
                &root,
                &wt_s,
                &branch,
                &commit,
            );
            outln!(
                "✓ landed {branch} → {}{}",
                &commit[..commit.len().min(12)],
                if gate_untrusted {
                    format!(" — {}", integrate::UNTRUSTED_GATE_LABEL)
                } else {
                    String::new()
                }
            );
            integrate::report_resyncs(&target, &resyncs);
        }
        AttemptOutcome::UpToDate { commit } => {
            if let Err(error) = crate::merge_ops::record_ready_land(
                &db,
                &admission,
                &crate::merge_ops::ReadyLandRecord {
                    branch: &branch,
                    repo_root: &root,
                    target_branch: &target,
                    result_oid: &commit,
                    up_to_date: true,
                },
            ) {
                anyhow::bail!(
                    "target already contains {commit}, but bookkeeping failed; verify the target ref and rerun `thegn merge drain` to reconcile. DB error: {error}"
                );
            }
            lifecycle(LifecycleEvent::Landed);
            outln!("{branch} already merged.");
        }
        AttemptOutcome::Conflict {
            paths,
            submodule_conflicts,
            driver_refusal,
            ..
        } => {
            lifecycle(LifecycleEvent::Failed);
            let detail =
                crate::integrate::conflict_details(&paths, &submodule_conflicts).join(", ");
            outln!(
                "✗ {branch} conflicts: {detail}{}",
                driver_refusal
                    .as_ref()
                    .map(|reason| format!("\n{reason}"))
                    .unwrap_or_default()
            );
            failure = Some(format!("land failed: {branch} conflicts"));
        }
        AttemptOutcome::GateFailed { .. } => {
            lifecycle(LifecycleEvent::Failed);
            outln!(
                "✗ {branch} breaks the build (gate red){}.",
                if gate_untrusted {
                    format!(" — {}", integrate::UNTRUSTED_GATE_LABEL)
                } else {
                    String::new()
                }
            );
            failure = Some(format!("land failed: {branch} gate red"));
        }
        AttemptOutcome::GateError { reason, log, .. } => {
            // The gate never ran: record it as an environment failure, not as a
            // verdict about the branch, and keep the log so the row can say why.
            let detail = if log.trim().is_empty() {
                reason.clone()
            } else {
                format!("{reason}\n{}", log.trim())
            };
            db.update_merge_status(
                &wt_s,
                thegn_core::attention::MqStatus::GateError.as_str(),
                None,
                None,
                Some(&detail),
            )?;
            lifecycle(LifecycleEvent::Failed);
            outln!("✗ {branch} was NOT gated — {reason}.");
            outln!("  The branch was not judged; fix the gate environment and re-run.");
            failure = Some(format!("land failed: {branch} gate could not run"));
        }
        AttemptOutcome::Unreachable { detail } => {
            db.update_merge_status(
                &wt_s,
                thegn_core::attention::MqStatus::Deferred.as_str(),
                None,
                Some(&detail),
                None,
            )?;
            lifecycle(LifecycleEvent::Failed);
            outln!("✗ {branch}: {detail}");
            failure = Some(format!("land failed: {branch} unreachable"));
        }
        AttemptOutcome::Ready { .. } => {
            // Unreachable with auto_land forced on, but handle for completeness.
            outln!("{branch} is ready but was not landed.");
            failure = Some(format!("{branch} is ready but was not landed"));
        }
    }
    if let Some(msg) = failure {
        // Detail already printed above (✗ line); bail with a terse, distinct
        // reason only to exit non-zero for scripting/CI — no double-print.
        anyhow::bail!("{msg}");
    }
    Ok(())
}

#[cfg(test)]
mod conflict_tests {
    use super::{inspect_conflict_body, parse_conflicted_paths, parse_decisions};
    use std::path::PathBuf;
    use thegn_core::merge_classify::{FileConflicts, HunkClass, classify_file};

    fn conflicted(path: &str) -> FileConflicts {
        let body = "a\n<<<<<<< ours\nx = 1\n||||||| base\n=======\ny = 2\n>>>>>>> theirs\nb\n";
        FileConflicts {
            path: path.to_string(),
            hunks: classify_file(body),
            inspection_error: None,
        }
    }

    fn unclassified(path: &str) -> FileConflicts {
        FileConflicts {
            path: path.to_string(),
            hunks: vec![],
            inspection_error: Some("binary conflict".to_string()),
        }
    }

    #[test]
    fn host_inspection_accepts_marker_shaped_content_in_both_forms() {
        let labeled_separator = concat!(
            "<<<<<<< HEAD\n",
            "ours\n",
            "||||||| base\n",
            "======= not the separator\n",
            "original content\n",
            "=======\n",
            "theirs\n",
            ">>>>>>> main\n",
        );
        let (hunks, error) = inspect_conflict_body(labeled_separator);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].class, HunkClass::Restructure);

        let smaller_opening = concat!(
            "<<<<<<<<< HEAD\n",
            "before\n",
            "<<<<<<< example\n",
            "after\n",
            "||||||||| base\n",
            "base\n",
            "=========\n",
            "theirs\n",
            ">>>>>>>>> main\n",
        );
        let (hunks, error) = inspect_conflict_body(smaller_opening);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].class, HunkClass::Restructure);
    }

    #[test]
    fn host_inspection_reports_malformed_markers_and_recovers_inner_hunks() {
        let (hunks, error) = inspect_conflict_body("<<<<<<< HEAD\nours\n");
        assert!(hunks.is_empty());
        assert!(
            error
                .as_deref()
                .is_some_and(|e| e.contains("malformed or incomplete")),
            "{error:?}"
        );

        let tangled = concat!(
            "<<<<<<< HEAD\n",
            "ours\n",
            "<<<<<<< HEAD\n",
            "ours2\n",
            "||||||| base\n",
            "b\n",
            "=======\n",
            "theirs2\n",
            ">>>>>>> main\n",
        );
        let (hunks, error) = inspect_conflict_body(tangled);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].class, HunkClass::Restructure);
        assert!(
            error
                .as_deref()
                .is_some_and(|e| e.contains("malformed or incomplete")),
            "{error:?}"
        );

        let (hunks, error) = inspect_conflict_body("fn main() {}\n");
        assert!(hunks.is_empty());
        assert!(
            error
                .as_deref()
                .is_some_and(|e| e.contains("no textual conflict markers")),
            "{error:?}"
        );
    }

    /// THE-3305: a path containing `=` must not be split at its first `=`.
    #[test]
    fn decision_key_with_equals_in_path_matches_the_known_item() {
        let file = conflicted("cfg/a=b.toml");
        let line = file.hunks.first().expect("one hunk").line;
        let key = format!("cfg/a=b.toml:{line}");
        let decisions = parse_decisions(
            &[file, unclassified("cfg/a")],
            &[format!("{key}=keep both"), "cfg/a=b=c".to_string()],
        )
        .unwrap();
        assert_eq!(decisions.get(&key).map(String::as_str), Some("keep both"));
        // `cfg/a=b=c`: the only known key it starts with (plus `=`) is the
        // unclassified-file key `cfg/a`, so the text is `b=c`.
        assert_eq!(decisions.get("cfg/a").map(String::as_str), Some("b=c"));
        assert_eq!(decisions.len(), 2);
    }

    #[test]
    fn classified_bare_path_does_not_shadow_another_files_hunk_key() {
        let first = conflicted("cfg/a");
        let line = first.hunks.first().expect("one hunk").line;
        let second = conflicted(&format!("cfg/a:{line}=keep"));
        let key = format!("cfg/a:{line}");
        let decisions = parse_decisions(&[first, second], &[format!("{key}=keep=both")]).unwrap();

        assert_eq!(decisions.get(&key).map(String::as_str), Some("keep=both"));
    }

    #[test]
    fn unknown_decision_key_falls_back_to_first_equals_and_empty_text_errors() {
        let decisions = parse_decisions(&[], &["x.rs:3=ours".to_string()]).unwrap();
        assert_eq!(decisions.get("x.rs:3").map(String::as_str), Some("ours"));
        assert!(parse_decisions(&[conflicted("x.rs")], &["x.rs=  ".to_string()]).is_err());
        assert!(parse_decisions(&[], &["no-equals".to_string()]).is_err());
    }

    #[test]
    fn nul_paths_preserve_whitespace_quotes_and_newlines() {
        let paths = parse_conflicted_paths(b"space name.rs\0quote\"name.rs\0line\nbreak.rs\0")
            .expect("valid raw paths");
        assert_eq!(
            paths,
            vec![
                PathBuf::from("space name.rs"),
                PathBuf::from("quote\"name.rs"),
                PathBuf::from("line\nbreak.rs"),
            ]
        );
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;

    #[test]
    fn provisioned_remote_without_return_credential_fails_before_local_db() {
        let _env = crate::testenv::EnvVarGuard::set(&[
            ("THEGN_REMOTE_ENV", "1"),
            ("THEGN_CONTROL_URL", ""),
            ("THEGN_CONTROL_TOKEN", ""),
        ]);
        let error = add_quiet(&Config::default(), Vec::new(), false, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("route_to_host credential is missing"));
        assert!(error.contains("`thegn serve`") && error.contains("reopen this worktree"));
        assert!(error.contains("no local queue row was created"));
    }

    #[test]
    fn trusted_repo_remote_mode_override_matches_provisioning_authority() {
        let root = std::path::Path::new("/repos/acme");
        let mut cfg = Config::default();
        cfg.merge_queue.remote_mode = thegn_core::config::MergeRemoteMode::Push;
        cfg.workspace.insert(
            thegn_core::config::workspace_slug(root),
            thegn_core::config::WorkspaceConfig {
                repo_path: Some(root.display().to_string()),
                merge_queue: thegn_core::config::MergeQueueOverlay {
                    remote_mode: Some(thegn_core::config::MergeRemoteMode::RouteToHost),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert_eq!(
            effective_remote_mode(&cfg, Some(root), false),
            thegn_core::config::MergeRemoteMode::RouteToHost
        );

        cfg.merge_queue.remote_mode = thegn_core::config::MergeRemoteMode::RouteToHost;
        cfg.workspace
            .get_mut(&thegn_core::config::workspace_slug(root))
            .unwrap()
            .merge_queue
            .remote_mode = Some(thegn_core::config::MergeRemoteMode::Push);
        assert_eq!(
            effective_remote_mode(&cfg, Some(root), true),
            thegn_core::config::MergeRemoteMode::Push,
            "repo-resolved push must ignore a stale return credential"
        );
        assert_eq!(
            effective_remote_mode(&cfg, None, true),
            thegn_core::config::MergeRemoteMode::RouteToHost,
            "credential is the authority hint only when no repo can be resolved"
        );
    }
}

#[cfg(test)]
mod queue_error_tests {
    use super::queue_error_kind;
    use std::time::Duration;

    #[test]
    fn classifies_busy_database_through_anyhow_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.sqlite");
        let first = rusqlite::Connection::open(&path).unwrap();
        first
            .execute_batch("CREATE TABLE held (value INTEGER);")
            .unwrap();
        first.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        let second = rusqlite::Connection::open(&path).unwrap();
        second.busy_timeout(Duration::ZERO).unwrap();
        let error = second
            .query_row("SELECT value FROM held", [], |row| row.get::<_, i64>(0))
            .unwrap_err();
        let error = anyhow::Error::from(error).context("merge queue unreadable");
        assert_eq!(queue_error_kind(&error), ("queue_busy", true));
    }

    #[test]
    fn classifies_corrupt_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.sqlite");
        std::fs::write(&path, b"not a sqlite database").unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        let error = conn
            .query_row("SELECT value FROM held", [], |row| row.get::<_, i64>(0))
            .unwrap_err();
        assert_eq!(
            queue_error_kind(&anyhow::Error::from(error)),
            ("queue_corrupt", false)
        );
    }

    #[test]
    fn classifies_incompatible_schema_access() {
        let error = anyhow::Error::new(thegn_core::db::MigrationAccessError::NewerSchema {
            observed: 99,
            supported: 1,
        });
        assert_eq!(queue_error_kind(&error), ("queue_incompatible", false));
    }

    fn injected_drain_failure(
        error: anyhow::Error,
    ) -> (anyhow::Result<()>, Vec<serde_json::Value>) {
        let mut docs = Vec::new();
        let result = super::drain_checked(
            true,
            || Err(error),
            |doc| {
                docs.push(doc.clone());
                Ok(())
            },
        );
        (result, docs)
    }

    #[test]
    fn late_drain_database_open_failure_emits_one_error_document_and_fails() {
        let (result, docs) =
            injected_drain_failure(anyhow::anyhow!("injected late database open failure"));
        assert!(result.is_err());
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0]["error"]["kind"], "queue_unavailable");
    }

    #[test]
    fn claim_observation_failure_emits_one_error_document_and_fails() {
        let (result, docs) =
            injected_drain_failure(anyhow::anyhow!("injected claim observation failure"));
        assert!(result.is_err());
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0]["error"]["kind"], "queue_unavailable");
    }

    #[test]
    fn outside_repository_refusal_emits_one_error_document_and_fails() {
        let (result, docs) = injected_drain_failure(anyhow::anyhow!("not inside a git repository"));
        assert!(result.is_err());
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0]["error"]["kind"], "queue_unavailable");
    }

    #[test]
    fn drain_routes_late_failures_and_early_refusal_through_checked_emitter() {
        let source = include_str!("merge.rs");
        let start = source.find("\nfn drain(").expect("drain exists");
        let end = start + source[start..].find("\n}\n").expect("drain ends");
        let body = &source[start..end];
        assert!(body.contains("drain_checked(json, repo_root, super::emit_json)?"));
        assert!(body.contains(
            "Err(error) => return Err(drain_checked(json, || Err(error), super::emit_json)?),"
        ));
        assert!(
            body.contains("return Err(drain_checked(json, || Err(error), super::emit_json)?);")
        );
        // THE-4178: the target resolves (checked) before anything enqueues or
        // re-stamps a row.
        assert!(
            body.contains("drain_checked(json, || drain_target(mq, &root), super::emit_json)?")
        );
        assert!(!body.contains("integrate::resolve_target("));
        let resolve = body.find("drain_target(").expect("resolves target");
        assert!(resolve < body.find("add_for_drain(").expect("enqueues"));
        assert!(resolve < body.find("set_merge_target(").expect("restamps"));
    }

    #[test]
    fn unknown_database_failures_remain_unavailable() {
        let error = anyhow::anyhow!("unspecified queue failure");
        assert_eq!(queue_error_kind(&error), ("queue_unavailable", false));
    }
}

#[cfg(test)]
mod progress_tests {
    use super::{progress_line, progress_line_with, terminal_row_text};
    use thegn_core::attention::MqStatus;

    #[test]
    fn progress_is_defined_for_every_persisted_status() {
        for status in MqStatus::ALL {
            let line = progress_line(status, "feature", "detail\nmore");
            let expected = status.is_held()
                || matches!(
                    status,
                    MqStatus::Landed | MqStatus::Ready | MqStatus::AgentRunning
                );
            assert_eq!(line.is_some(), expected, "{status:?}");
        }
        assert!(
            progress_line(MqStatus::GateError, "feature", "reason")
                .unwrap()
                .contains("NOT gated")
        );
        assert!(
            progress_line(MqStatus::AgentBlocked, "feature", "reason")
                .unwrap()
                .contains("environment/isolation policy")
        );
        for status in [MqStatus::Deferred, MqStatus::GateFailed] {
            assert!(
                progress_line(status, "feature", "reason")
                    .unwrap()
                    .contains("deferred")
            );
        }
    }

    #[test]
    fn progress_neutralises_escape_sequences_in_branch_and_detail() {
        for status in MqStatus::ALL {
            let Some(line) = progress_line(
                status,
                "feat\u{1b}[2J",
                "gate \u{1b}]52;c;cHduZWQ=\u{7}red\nlog tail",
            ) else {
                continue;
            };
            assert!(!line.chars().any(char::is_control), "{status:?}: {line:?}");
            assert!(line.contains("gate"), "{status:?}: {line:?}");
        }
    }

    #[test]
    fn progress_keeps_full_detail_only_for_landed_ready_and_running() {
        for status in MqStatus::ALL {
            let Some(line) = progress_line(status, "feature", "headline\nlog tail") else {
                continue;
            };
            let wants_full_detail = matches!(
                status,
                MqStatus::Landed | MqStatus::Ready | MqStatus::AgentRunning
            );
            assert_eq!(
                line.contains("log tail"),
                wants_full_detail,
                "{status:?}: {line:?}"
            );
        }
    }

    #[test]
    fn progress_sanitises_only_the_branch_and_detail_each_status_prints() {
        let full = "headline\nlog tail";
        for status in MqStatus::ALL {
            let seen = std::cell::RefCell::new(Vec::<String>::new());
            let output = progress_line_with(status, "feature", full, |text| {
                seen.borrow_mut().push(text.to_owned());
                terminal_row_text(text)
            });
            let sanitised = seen.borrow();
            if matches!(
                status,
                MqStatus::Queued | MqStatus::Folding | MqStatus::Verifying
            ) {
                assert!(output.is_none(), "{status:?}");
                assert!(sanitised.is_empty(), "{status:?}: {sanitised:?}");
                continue;
            }
            assert!(output.is_some(), "{status:?}");
            let wants_full_detail = matches!(
                status,
                MqStatus::Landed | MqStatus::Ready | MqStatus::AgentRunning
            );
            let expected: Vec<&str> = if wants_full_detail {
                vec!["feature", full]
            } else {
                vec!["feature", "headline"]
            };
            let calls: Vec<&str> = sanitised.iter().map(String::as_str).collect();
            assert_eq!(calls, expected, "{status:?}");
        }
    }
}

#[cfg(test)]
mod gate_verdict_tests {
    use super::{
        MqStatus, drain_json, gate_result_isolated, gate_verdict_summary, integrate, progress_line,
    };
    use crate::merge_driver::{DriveOutcome, GateVerdictReport};

    #[test]
    fn drain_json_reports_gate_phase_and_class_and_keeps_compatibility_list() {
        let outcome = DriveOutcome {
            gate_error: vec!["feature".into()],
            gate_verdicts: vec![GateVerdictReport {
                branch: "feature".into(),
                verdict: "error".into(),
                phase: "setup".into(),
                class: "timeout".into(),
                reason: "setup command timed out".into(),
            }],
            ..Default::default()
        };
        let json = drain_json("main", &outcome, None);
        assert_eq!(json["gate_error"][0], "feature");
        assert_eq!(json["gate_verdicts"][0]["branch"], "feature");
        assert_eq!(json["gate_verdicts"][0]["verdict"], "error");
        assert_eq!(json["gate_verdicts"][0]["phase"], "setup");
        assert_eq!(json["gate_verdicts"][0]["class"], "timeout");
    }

    #[test]
    fn human_gate_verdict_summary_neutralises_controls_and_json_keeps_original_reason() {
        let reason = "gate failed\u{1b}]52;c;cHduZWQ=\u{7}";
        let verdict = GateVerdictReport {
            branch: "feature".into(),
            verdict: "failed".into(),
            phase: "gate".into(),
            class: "failure".into(),
            reason: reason.into(),
        };
        let summary = gate_verdict_summary(&verdict);
        assert!(!summary.chars().any(char::is_control), "{summary:?}");
        assert!(summary.contains("gate failed"));

        let outcome = DriveOutcome {
            gate_verdicts: vec![verdict],
            ..Default::default()
        };
        assert_eq!(
            drain_json("main", &outcome, None)["gate_verdicts"][0]["reason"],
            reason
        );
    }

    #[test]
    fn host_gate_result_is_labeled_in_cli_and_json_but_sealed_is_not() {
        let host = DriveOutcome {
            ready: vec!["feature".into()],
            ..Default::default()
        };
        let host_detail = format!(
            "gated green — awaiting land\n{}",
            integrate::UNTRUSTED_GATE_LABEL
        );
        assert!(
            progress_line(MqStatus::Ready, "feature", &host_detail)
                .unwrap()
                .contains(integrate::UNTRUSTED_GATE_LABEL)
        );
        let isolated = gate_result_isolated(
            true,
            "cargo test",
            thegn_core::config::GateSandbox::Off,
            &host,
        );
        assert_eq!(drain_json("main", &host, isolated)["isolated"], false);

        let sealed_detail = "gated green — awaiting land";
        assert!(
            !progress_line(MqStatus::Ready, "feature", sealed_detail)
                .unwrap()
                .contains(integrate::UNTRUSTED_GATE_LABEL)
        );
        let isolated = gate_result_isolated(
            true,
            "cargo test",
            thegn_core::config::GateSandbox::Sealed,
            &host,
        );
        assert_eq!(drain_json("main", &host, isolated)["isolated"], true);
    }

    #[test]
    fn no_gate_verdict_does_not_claim_host_isolation() {
        let outcome = DriveOutcome {
            gate_error: vec!["feature".into()],
            deferred: vec!["unreachable".into()],
            ..Default::default()
        };
        let isolated = gate_result_isolated(
            true,
            "cargo test",
            thegn_core::config::GateSandbox::Off,
            &outcome,
        );
        assert!(drain_json("main", &outcome, isolated)["isolated"].is_null());

        let ungated = DriveOutcome {
            ready: vec!["feature".into()],
            ..Default::default()
        };
        assert!(
            gate_result_isolated(
                false,
                "cargo test",
                thegn_core::config::GateSandbox::Off,
                &ungated,
            )
            .is_none()
        );
    }
}

#[cfg(test)]
mod provider_warning_tests {
    use super::provider_row_warning;

    #[test]
    fn provider_row_warning_names_the_pull() {
        let warning = provider_row_warning("feature\n", "/tmp/wt\t", "dev\0", "sandbox\r");

        assert!(warning.contains("thegn env pull"));
        assert!(warning.contains("thegn land"));
        assert!(!warning.chars().any(char::is_control), "{warning:?}");
    }
}

#[cfg(test)]
mod retry_tests {
    use super::{MergeRetryOutcome, retry_message};

    #[test]
    fn retry_messages_are_distinct() {
        let worktree = "/private/repo/feature";
        assert_eq!(
            retry_message(worktree, &MergeRetryOutcome::Rearmed),
            Ok("Re-queued for the next drain.")
        );
        assert_eq!(
            retry_message(worktree, &MergeRetryOutcome::NotQueued),
            Err(format!("{worktree} is not in the merge queue."))
        );
        assert_eq!(
            retry_message(
                worktree,
                &MergeRetryOutcome::NotRetryable {
                    status: "ready".into()
                }
            ),
            Err("cannot retry a ready row: retry re-arms deferred, gate_failed, gate_error, agent_blocked or needs_human rows".into())
        );
        assert_eq!(
            retry_message(worktree, &MergeRetryOutcome::Claimed),
            Err(format!(
                "{worktree} is being worked by a drain; retry it after the drain finishes"
            ))
        );
    }
}

#[cfg(test)]
mod list_claim_tests {
    use super::{ClaimJson, ListedRow, claim_json, claim_suffix, landed_suffix, list_line};
    use std::path::Path;
    use thegn_core::db::{Db, MergeQueueRow};
    use thegn_core::db_merge_landed::MergeLandedProvenance;
    use thegn_core::store::{
        MergeCandidate, MergeClaimRequest, MergeClaimView, MergeStatusFields, WorkspaceStore,
        WorktreeAuxStore,
    };
    use thegn_core::util;

    fn claim_view(phase: &str, lease_until_ms: Option<i64>) -> MergeClaimView {
        MergeClaimView {
            worktree: "/repo/worktree".to_owned(),
            generation: 7,
            phase: phase.to_owned(),
            lease_until_ms,
            owner_hint: Some("thegn pid 42".to_owned()),
        }
    }

    fn row() -> MergeQueueRow {
        MergeQueueRow {
            worktree: "/repo/worktree".to_owned(),
            branch: "feature".to_owned(),
            target_branch: "main".to_owned(),
            status: "ready".to_owned(),
            queued_at: 1,
            updated_at: 2,
            result_oid: Some("fold-oid".to_owned()),
            conflict_paths: None,
            error_detail: None,
            location: "local".to_owned(),
            agent_attempts: 3,
            isolated: false,
        }
    }

    #[test]
    fn claim_json_is_null_for_unclaimed_rows() {
        assert_eq!(claim_json(None, 100), None);
        assert_eq!(
            claim_json(Some(&claim_view("unclaimed", Some(200))), 100),
            None
        );
    }

    #[test]
    fn merge_queue_json_marks_host_gate_results_untrusted() {
        let mut host = row();
        host.error_detail = Some(crate::integrate::UNTRUSTED_GATE_LABEL.to_owned());
        let host_json = serde_json::to_value(host).unwrap();
        assert_eq!(host_json["isolated"], false);
        assert!(
            host_json["error_detail"]
                .as_str()
                .unwrap()
                .contains(crate::integrate::UNTRUSTED_GATE_LABEL)
        );

        let mut sealed = row();
        sealed.isolated = true;
        let sealed_json = serde_json::to_value(sealed).unwrap();
        assert_eq!(sealed_json["isolated"], true);
        assert!(sealed_json["error_detail"].is_null());
    }

    #[test]
    fn claim_json_marks_live_and_expired_claims() {
        let live_view = claim_view("claimed_no_child", Some(101));
        let live = claim_json(Some(&live_view), 100).unwrap();
        assert_eq!(
            live,
            ClaimJson {
                phase: "claimed_no_child".to_owned(),
                generation: 7,
                lease_until_ms: Some(101),
                owner_hint: Some("thegn pid 42".to_owned()),
                live: true,
            }
        );

        let expired_view = claim_view("claimed_no_child", Some(99));
        let expired = claim_json(Some(&expired_view), 100).unwrap();
        assert!(!expired.live);
        assert_eq!(expired.phase, "claimed_no_child");
        assert_eq!(expired.generation, 7);
        assert_eq!(expired.lease_until_ms, Some(99));
        assert_eq!(expired.owner_hint.as_deref(), Some("thegn pid 42"));
    }

    #[test]
    fn listed_row_json_keeps_row_fields_and_adds_claim() {
        let view = claim_view("claimed_no_child", Some(101));
        let fixture_row = row();
        let listed = ListedRow {
            row: &fixture_row,
            claim: claim_json(Some(&view), 100),
            landed: None,
            cleanup_class: None,
        };
        let value = serde_json::to_value(listed).unwrap();
        assert_eq!(value["worktree"], "/repo/worktree");
        assert_eq!(value["branch"], "feature");
        assert_eq!(value["status"], "ready");
        assert_eq!(value["agent_attempts"], 3);
        assert_eq!(value["claim"]["phase"], "claimed_no_child");
        assert!(value["claim"]["live"].as_bool().unwrap());
        let serialized = value.to_string();
        assert!(!serialized.contains("owner_token"));

        let unclaimed = ListedRow {
            row: &fixture_row,
            claim: claim_json(None, 100),
            landed: None,
            cleanup_class: None,
        };
        let unclaimed_value = serde_json::to_value(unclaimed).unwrap();
        assert!(unclaimed_value["claim"].is_null());
    }

    #[test]
    fn listed_row_json_carries_identity_drift() {
        let mut fixture_row = row();
        fixture_row.error_detail = Some(thegn_core::merge_identity_drift::candidate_drift_detail(
            "r",
        ));
        let view = claim_view("claimed_no_child", Some(101));
        let listed = ListedRow {
            row: &fixture_row,
            claim: claim_json(Some(&view), 100),
            landed: None,
            cleanup_class: None,
        };

        let value = serde_json::to_value(listed).unwrap();
        assert_eq!(value["identity_drift"]["reason"], "r");
        assert_eq!(value["claim"]["phase"], "claimed_no_child");
    }

    #[test]
    fn listed_row_json_carries_headless_hold_code() {
        let mut fixture_row = row();
        fixture_row.status = "agent_blocked".to_owned();
        fixture_row.error_detail = Some(
            thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform
                .hold_detail("headless agent handoff is unsupported; held"),
        );
        let listed = ListedRow {
            row: &fixture_row,
            claim: None,
            landed: None,
            cleanup_class: None,
        };

        let value = serde_json::to_value(listed).unwrap();
        assert_eq!(value["headless_hold_code"], "unsupported_headless_platform");
        assert!(value["error_detail"].as_str().unwrap().contains("held"));
    }

    #[test]
    fn gate_log_marker_is_not_decoded_as_a_headless_hold() {
        let mut fixture_row = row();
        fixture_row.status = "gate_failed".to_owned();
        fixture_row.error_detail = Some(
            "gate printed this literally\n[thegn-headless-hold:v1:unsupported_headless_platform]"
                .to_owned(),
        );
        let listed = ListedRow {
            row: &fixture_row,
            claim: None,
            landed: None,
            cleanup_class: None,
        };

        let value = serde_json::to_value(&fixture_row).unwrap();
        assert!(value["headless_hold_code"].is_null());
        let line = list_line(&listed, 100, 100);
        assert!(line.contains("gate printed this literally"), "{line}");
        assert!(line.contains("[thegn-headless-hold:v1:"), "{line}");
    }

    #[test]
    fn listed_row_json_surfaces_cleanup_class_id() {
        let mut fixture_row = row();
        fixture_row.error_detail = Some(
            thegn_core::merge_sweep::CleanupRetry {
                attempts: 1,
                next_at: 42,
                class_id: Some("removal".into()),
            }
            .marker(),
        );
        let listed = ListedRow {
            row: &fixture_row,
            claim: None,
            landed: None,
            cleanup_class: thegn_core::merge_sweep::CleanupRetry::from_detail(
                fixture_row.error_detail.as_deref(),
            )
            .and_then(|retry| retry.class_id),
        };

        let value = serde_json::to_value(listed).unwrap();
        assert_eq!(value["cleanup_class"], "removal");
    }

    #[test]
    fn list_line_neutralises_hostile_conflict_paths_detail_and_owner() {
        let mut conflicted = row();
        conflicted.status = "deferred".to_owned();
        conflicted.conflict_paths =
            Some("src/a.rs\nevil\u{1b}[2J\u{1b}]0;pwned\u{7}.rs".to_owned());
        let claim = ClaimJson {
            phase: "claimed_no_child".to_owned(),
            generation: 1,
            lease_until_ms: Some(61_000),
            owner_hint: Some("drain\u{1b}[31m".to_owned()),
            live: true,
        };
        let listed = ListedRow {
            row: &conflicted,
            claim: Some(claim),
            landed: None,
            cleanup_class: None,
        };
        let line = super::list_line(&listed, 1_000, 1);
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(
            line.starts_with("  deferred feature → main  — src/a.rs, evil"),
            "{line:?}"
        );

        let mut failed = row();
        failed.error_detail = Some("gate red\n\u{1b}]52;c;Y2xpcA==\u{7}tail".to_owned());
        let listed = ListedRow {
            row: &failed,
            claim: None,
            landed: None,
            cleanup_class: None,
        };
        let line = super::list_line(&listed, 1_000, 1);
        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(line.contains("— gate red, "), "{line:?}");
    }

    #[test]
    fn claim_suffix_names_owner_phase_and_lease() {
        assert_eq!(claim_suffix(None, 1_000), "");
        let live = ClaimJson {
            phase: "claimed_no_child".to_owned(),
            generation: 1,
            lease_until_ms: Some(61_000),
            owner_hint: Some("drain-a".to_owned()),
            live: true,
        };
        assert_eq!(
            claim_suffix(Some(&live), 1_000),
            "  [claimed by drain-a, claimed_no_child, lease 60s left]"
        );
        let expired = ClaimJson {
            live: false,
            lease_until_ms: Some(1_000),
            ..live.clone()
        };
        assert_eq!(
            claim_suffix(Some(&expired), 6_000),
            "  [claim by drain-a expired 5s ago, recoverable]"
        );
        let unavailable = ClaimJson {
            live: false,
            lease_until_ms: None,
            ..live.clone()
        };
        assert_eq!(
            claim_suffix(Some(&unavailable), 1_000),
            "  [claim by drain-a, claimed_no_child, lease unavailable]"
        );
        let unknown = ClaimJson {
            owner_hint: None,
            ..live
        };
        assert!(claim_suffix(Some(&unknown), 1_000).contains("unknown owner"));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "deterministic real-Git fixture for the store observation"
    )]
    fn init_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        let output = util::git_cmd(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["init", "-q", "-b", "main"])
            .output()
            .unwrap();
        assert!(output.status.success());
        for args in [
            &["config", "user.name", "Thegn Test"][..],
            &["config", "user.email", "thegn@example.invalid"][..],
            &["config", "commit.gpgsign", "false"][..],
        ] {
            let output = util::git_cmd(path)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success());
        }
        std::fs::write(path.join("base.txt"), "base\n").unwrap();
        for args in [
            &["add", "-A"][..],
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "base"][..],
        ] {
            let output = util::git_cmd(path)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success());
        }
    }

    #[test]
    fn observed_claim_round_trips_through_the_store() {
        let temp = tempfile::tempdir().unwrap();
        init_repo(temp.path());
        let worktree = temp.path().to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();
        db.put_worktree("main", &worktree, &worktree, "main", None, None)
            .unwrap();
        db.enqueue_merge(&worktree, "main", "main").unwrap();
        db.update_merge_status(&worktree, "ready", Some("fold-oid"), None, None)
            .unwrap();
        db.admit_merge_claim(&MergeClaimRequest {
            worktree: worktree.clone(),
            branch: "main".to_owned(),
            repo_root: worktree.clone(),
            target_branch: "main".to_owned(),
            location: String::new(),
            expected_status: "ready".to_owned(),
            lease_until_ms: util::now_ms() + 60_000,
            owner_hint: Some("test-drain".to_owned()),
        })
        .unwrap()
        .unwrap();

        // Positive control: the token-free observation API already persists and reads this claim.
        let observed = db.observe_merge_claim(&worktree).unwrap();
        let claim = claim_json(observed.as_ref(), util::now_ms()).unwrap();
        assert!(claim.live);
        assert_eq!(claim.owner_hint.as_deref(), Some("test-drain"));
    }

    #[test]
    fn landed_suffix_names_the_present_parts_with_short_oids() {
        let source = "a".repeat(40);
        let base = "b".repeat(40);
        let result = "c".repeat(40);
        let landed = MergeLandedProvenance {
            source_oid: Some(source.clone()),
            target_base_oid: Some(base.clone()),
            result_oid: result.clone(),
        };
        assert_eq!(
            landed_suffix(Some(&landed)),
            format!(
                "  [source {}, base {}, result {}]",
                &source[..12],
                &base[..12],
                &result[..12]
            )
        );

        let source_only = MergeLandedProvenance {
            source_oid: Some(source.clone()),
            target_base_oid: None,
            result_oid: result.clone(),
        };
        assert_eq!(
            landed_suffix(Some(&source_only)),
            format!("  [source {}, result {}]", &source[..12], &result[..12])
        );
        let base_only = MergeLandedProvenance {
            source_oid: None,
            target_base_oid: Some(base.clone()),
            result_oid: result.clone(),
        };
        assert_eq!(
            landed_suffix(Some(&base_only)),
            format!("  [base {}, result {}]", &base[..12], &result[..12])
        );
    }

    #[test]
    fn landed_suffix_is_empty_for_a_result_only_triple() {
        assert_eq!(landed_suffix(None), "");
        assert_eq!(
            landed_suffix(Some(&MergeLandedProvenance {
                source_oid: None,
                target_base_oid: None,
                result_oid: "c".repeat(40),
            })),
            ""
        );
    }

    #[test]
    fn landed_suffix_neutralises_control_characters() {
        let landed = MergeLandedProvenance {
            source_oid: Some("abc\u{1b}[31m\n12345678901234567890".to_owned()),
            target_base_oid: Some("b".repeat(40)),
            result_oid: "c".repeat(40),
        };
        let suffix = landed_suffix(Some(&landed));
        assert!(!suffix.contains('\u{1b}'));
        assert!(!suffix.contains('\n'));
    }

    #[test]
    fn listed_row_json_carries_landed_provenance_or_null() {
        let fixture_row = row();
        let unlanded = ListedRow {
            row: &fixture_row,
            claim: None,
            landed: None,
            cleanup_class: None,
        };
        let unlanded_value = serde_json::to_value(unlanded).unwrap();
        assert!(unlanded_value["landed"].is_null());

        let source = "a".repeat(40);
        let base = "b".repeat(40);
        let result = "c".repeat(40);
        let landed = ListedRow {
            row: &fixture_row,
            claim: None,
            landed: Some(MergeLandedProvenance {
                source_oid: Some(source.clone()),
                target_base_oid: Some(base.clone()),
                result_oid: result.clone(),
            }),
            cleanup_class: None,
        };
        let landed_value = serde_json::to_value(landed).unwrap();
        assert_eq!(landed_value["landed"]["source_oid"], source);
        assert_eq!(landed_value["landed"]["target_base_oid"], base);
        assert_eq!(landed_value["landed"]["result_oid"], result);

        let source_missing = ListedRow {
            row: &fixture_row,
            claim: None,
            landed: Some(MergeLandedProvenance {
                source_oid: None,
                target_base_oid: Some("b".repeat(40)),
                result_oid: "c".repeat(40),
            }),
            cleanup_class: None,
        };
        let source_missing_value = serde_json::to_value(source_missing).unwrap();
        assert!(source_missing_value["landed"]["source_oid"].is_null());
    }

    #[test]
    fn landed_provenance_reads_back_through_the_store_for_a_landed_row() {
        let db = Db::open_memory().unwrap();
        db.put_worktree("main", "/r", "/r/wt", "main", None, None)
            .unwrap();
        db.enqueue_merge_candidate(
            "/r/wt",
            "main",
            "main",
            &MergeCandidate {
                branch_ref: "refs/heads/main".into(),
                candidate_oid: "a".repeat(40),
            },
        )
        .unwrap();
        let claim = db
            .admit_merge_claim(&MergeClaimRequest {
                worktree: "/r/wt".into(),
                branch: "main".into(),
                repo_root: "/r".into(),
                target_branch: "main".into(),
                location: String::new(),
                expected_status: "queued".into(),
                lease_until_ms: util::now_ms() + 60_000,
                owner_hint: None,
            })
            .unwrap()
            .unwrap();
        let claim = db
            .replace_merge_status_claimed(&claim, "folding", &MergeStatusFields::default())
            .unwrap();
        db.land_merge_status_claimed(
            &claim,
            &MergeStatusFields {
                result_oid: Some("c".repeat(40)),
                ..Default::default()
            },
            &"b".repeat(40),
        )
        .unwrap();
        let landed = db.merge_landed_provenance("/r/wt").unwrap();
        let suffix = landed_suffix(landed.as_ref());
        assert!(suffix.contains("source aaaaaaaaaaaa"));
        assert!(suffix.contains("base bbbbbbbbbbbb"));
        assert!(suffix.contains("result cccccccccccc"));
    }
}

#[cfg(test)]
mod claim_conflict_tests {
    use super::*;

    #[test]
    fn clear_keeps_the_kept_claimed_message_unwrapped() {
        let kept = clear_error_context(anyhow::Error::new(crate::merge_ops::ClearKeptClaimed {
            removed: 1,
            kept: vec!["/r/a".into()],
        }));
        assert!(!kept.to_string().contains("merge queue unavailable"));
        assert!(kept.to_string().contains("kept 1 claimed"));

        let database = clear_error_context(anyhow::anyhow!("boom"));
        assert!(database.to_string().contains("merge queue unavailable"));
    }

    #[test]
    fn rm_names_the_drain() {
        assert!(rm_claimed_message("/r/a").contains("being worked by a drain"));
    }

    #[test]
    fn rm_removes_the_literal_stored_key_and_keeps_the_canonical_row() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            // Directory symlinks are unavailable to unprivileged Windows tests.
            return;
        }
        let alias = temp.path().to_string_lossy().into_owned();
        let real = temp.real_path().to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();
        db.enqueue_merge(&alias, "remote", "main").unwrap();
        db.enqueue_merge(&real, "local", "main").unwrap();

        rm_in(&Config::default(), &db, Some(alias)).unwrap();
        let left = db.list_merge_queue().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].worktree, real);

        // A local alias with no literal row still resolves to the canonical row.
        let alias = temp.path().to_string_lossy().into_owned();
        rm_in(&Config::default(), &db, Some(alias)).unwrap();
        assert!(db.list_merge_queue().unwrap().is_empty());
    }
}

#[cfg(test)]
mod sweep_label_tests {
    use super::{
        SWEEP_INDEX_BUILDS, SWEEP_LOOKUPS, sweep_discard_labels, sweep_discard_reason,
    };
    use std::collections::HashSet;
    use std::sync::atomic::Ordering;

    #[test]
    fn discard_reason_distinguishes_build_and_tool_state() {
        let build: HashSet<String> = ["swept-a".to_string()].into_iter().collect();
        let tool: HashSet<String> = ["swept-b".to_string()].into_iter().collect();
        assert_eq!(
            sweep_discard_reason("swept-a", &build, &tool),
            " (discarded build state)"
        );
        assert_eq!(
            sweep_discard_reason("swept-b", &build, &tool),
            " (discarded seeded tool state)"
        );
        assert_eq!(sweep_discard_reason("swept-c", &build, &tool), "");
        let both: HashSet<String> = ["swept-a".to_string()].into_iter().collect();
        assert_eq!(
            sweep_discard_reason("swept-a", &both, &both),
            " (discarded build and seeded tool state)"
        );
    }

    #[test]
    fn discard_lookup_work_stays_bounded_as_discard_lists_grow() {
        let build: Vec<String> = (0..64).map(|i| format!("build-{i}")).collect();
        let tool: Vec<String> = (0..128).map(|i| format!("tool-{i}")).collect();
        let collected: Vec<String> = (0..16).map(|i| format!("branch-{i}")).collect();
        SWEEP_INDEX_BUILDS.store(0, Ordering::SeqCst);
        SWEEP_LOOKUPS.store(0, Ordering::SeqCst);

        let labels = sweep_discard_labels(&collected, &build, &tool);

        assert_eq!(labels.len(), collected.len());
        assert!(labels.iter().all(|(_, reason)| reason.is_empty()));
        assert_eq!(SWEEP_INDEX_BUILDS.load(Ordering::SeqCst), 1);
        assert_eq!(SWEEP_LOOKUPS.load(Ordering::SeqCst), collected.len() * 2);
    }
}

#[cfg(test)]
mod legacy_queue_tests {
    use super::{
        DrainEnqueueContext, enqueue_drain_candidates, legacy_row_checks, reset_legacy_row_checks,
    };
    use std::path::Path;
    use thegn_core::config::Config;
    use thegn_core::db::Db;
    use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};
    use thegn_core::util;

    #[expect(
        clippy::disallowed_methods,
        reason = "deterministic real-Git fixture for the drain enqueue path"
    )]
    fn git(dir: &Path, args: &[&str]) {
        let output = util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        git(path, &["init", "-q", "-b", "main"]);
        git(path, &["config", "user.name", "Thegn Test"]);
        git(path, &["config", "user.email", "thegn@example.invalid"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("base.txt"), "base\n").unwrap();
        git(path, &["add", "-A"]);
        git(path, &["commit", "-q", "-m", "base"]);
    }

    #[test]
    fn drain_target_refuses_instead_of_head() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        let mq = Config::default().merge_queue;
        assert_eq!(super::drain_target(&mq, &repo).unwrap(), "main");
        // origin/HEAD pointing at a non-remote ref makes the probe fail.
        git(
            &repo,
            &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/heads/main"],
        );
        let error = super::drain_target(&mq, &repo).unwrap_err().to_string();
        assert!(error.contains("merge target unavailable"), "{error}");
    }

    #[test]
    fn drain_checks_each_candidate_legacy_row_and_explicit_add_still_adopts() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        let repo_s = std::fs::canonicalize(&repo)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut candidates = Vec::new();
        for branch in ["feat-one", "feat-two", "feat-three"] {
            let wt = temp.path().join(branch);
            let wt_s = wt.to_string_lossy().into_owned();
            git(&repo, &["worktree", "add", "-q", "-b", branch, &wt_s]);
            let wt_s = std::fs::canonicalize(&wt)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            candidates.push((branch.to_string(), wt_s));
        }
        let db = Db::open_memory().unwrap();
        for (branch, wt) in &candidates {
            db.put_worktree(branch, &repo_s, wt, branch, None, None)
                .unwrap();
        }
        let existing_legacy = candidates[1].1.clone();
        db.enqueue_merge(&existing_legacy, "feat-two", "main")
            .unwrap();
        let injected_legacy = candidates[2].1.clone();

        let mut mq = Config::default().merge_queue;
        mq.organize_folders = false;
        mq.gate_command.clear();
        let ctx = DrainEnqueueContext {
            db: &db,
            mq: &mq,
            root: repo.as_path(),
            target: "main",
            admin_why: None,
            quiet: true,
            skip_legacy: true,
        };
        reset_legacy_row_checks();
        enqueue_drain_candidates(&ctx, candidates.iter().map(|(b, w)| (b, w)), |wt| {
            if wt == injected_legacy.as_str() {
                db.enqueue_merge(wt, "feat-three", "main")?;
            }
            Ok(())
        })
        .unwrap();

        assert_eq!(
            legacy_row_checks(),
            candidates.len(),
            "one indexed legacy lookup per candidate, no queue scan"
        );
        assert!(
            db.merge_enqueue_identity(&candidates[0].1)
                .unwrap()
                .is_some(),
            "a normal candidate captures its identity"
        );
        assert!(
            db.merge_enqueue_identity(&existing_legacy)
                .unwrap()
                .is_none(),
            "an existing legacy row stays held during drain --all"
        );
        assert!(
            db.merge_enqueue_identity(&injected_legacy)
                .unwrap()
                .is_none(),
            "a legacy row created after initial enumeration stays held"
        );

        let explicit_ctx = DrainEnqueueContext {
            skip_legacy: false,
            ..ctx
        };
        reset_legacy_row_checks();
        enqueue_drain_candidates(
            &explicit_ctx,
            candidates[1..2].iter().map(|(b, w)| (b, w)),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(legacy_row_checks(), 0, "explicit add does not skip legacy rows");
        assert!(
            db.merge_enqueue_identity(&existing_legacy)
                .unwrap()
                .is_some(),
            "explicit merge add captures and adopts a fresh identity"
        );
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    fn event(actor: &str) -> MergeQueueEvent {
        MergeQueueEvent {
            worktree: "/repo/wt".to_owned(),
            operation: "retry".to_owned(),
            outcome: "rearmed".to_owned(),
            old_status: "gate_failed".to_owned(),
            new_status: Some("queued".to_owned()),
            row_updated_at: 5,
            candidate_oid: Some("a".repeat(40)),
            result_oid: None,
            target_base_oid: None,
            actor: actor.to_owned(),
            at_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn history_line_names_operation_statuses_actor_and_short_oids() {
        let line = history_line(&event("thegn pid 42"));
        assert!(line.contains("2023-11-14 22:13:20 UTC"));
        assert!(line.contains("retry rearmed"));
        assert!(line.contains("gate_failed -> queued"));
        assert!(line.contains("by thegn pid 42"));
        assert!(line.contains("candidate aaaaaaaaaaaa"));
        assert!(!line.contains(&"a".repeat(40)));
    }

    #[test]
    fn history_line_neutralises_control_characters() {
        let line = history_line(&event("evil\u{1b}]52;c;x\u{7}"));
        assert!(!line.contains('\u{1b}'));
        assert!(!line.contains('\u{7}'));
    }

    #[test]
    fn history_json_keeps_every_event_field() {
        let value = serde_json::to_value(history_json(&[event("a")])).unwrap();
        assert_eq!(value[0]["worktree"], "/repo/wt");
        assert_eq!(value[0]["operation"], "retry");
        assert_eq!(value[0]["outcome"], "rearmed");
        assert_eq!(value[0]["old_status"], "gate_failed");
        assert_eq!(value[0]["new_status"], "queued");
        assert_eq!(value[0]["row_updated_at"], 5);
        assert_eq!(value[0]["candidate_oid"], "a".repeat(40));
        assert!(value[0]["result_oid"].is_null());
        assert_eq!(value[0]["actor"], "a");
        assert_eq!(value[0]["at_ms"], 1_700_000_000_000_i64);
    }

    #[test]
    fn history_json_is_empty_when_there_are_no_events() {
        let value = serde_json::to_value(history_json(&[])).unwrap();
        assert_eq!(value, serde_json::json!([]));
    }

    #[test]
    fn history_line_shows_the_short_target_base() {
        let event = MergeQueueEvent {
            target_base_oid: Some("b".repeat(40)),
            ..event("thegn pid 42")
        };
        let line = history_line(&event);
        assert!(line.contains("base bbbbbbbbbbbb"));
        assert!(!line.contains(&"b".repeat(40)));
    }

    #[test]
    fn history_json_carries_target_base_oid() {
        let event_with_base = MergeQueueEvent {
            target_base_oid: Some("b".repeat(40)),
            ..event("a")
        };
        let value = serde_json::to_value(history_json(&[event_with_base, event("b")])).unwrap();
        assert_eq!(value[0]["target_base_oid"], "b".repeat(40));
        assert!(value[1]["target_base_oid"].is_null());
    }

    #[test]
    fn history_empty_message_sanitises_the_worktree_path() {
        let message = history_empty_message("/repo/wt\u{1b}]52;c;x\u{7}");
        assert_eq!(message, "No merge-queue history for /repo/wt�]52;c;x�.");
        assert!(!message.contains('\u{1b}'));
        assert!(!message.contains('\u{7}'));
    }

    #[test]
    fn history_limit_outside_one_to_cap_is_refused() {
        let low_error = history_limit(0).unwrap_err().to_string();
        let high_error = history_limit(201).unwrap_err().to_string();
        assert!(low_error.contains("200"));
        assert!(high_error.contains("200"));
        assert_eq!(history_limit(1).unwrap(), 1);
        assert_eq!(history_limit(200).unwrap(), 200);
    }

    #[test]
    fn history_reads_a_recorded_remove_event() {
        let db = Db::open_memory().unwrap();
        db.enqueue_merge("/repo/wt", "feature", "main").unwrap();
        db.remove_merge_entry("/repo/wt").unwrap();
        let events = db.merge_queue_events("/repo/wt", 20).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].operation, "remove");
        assert_eq!(events[0].outcome, "deleted");
        assert!(history_line(&events[0]).contains("remove deleted"));
    }
}
