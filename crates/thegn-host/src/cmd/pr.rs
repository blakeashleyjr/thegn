//! `thegn pr <action>` — pull-request data + actions for a worktree, through
//! the forge seam (`thegn_core::forge::Forge`, resolved per worktree by the
//! process's `ForgeSet`).
//!
//! `status` prints a human summary (and warms the panel cache the native host
//! reads); the native host refreshes the same feed in-process
//! (`hydrate.rs` `spawn_pr_cache_refresh`).

use anyhow::Result;
use thegn_core::db::Db;
use thegn_core::forge::model::{CreateOpts, MergeMethod, PanelState, PrPanel, ReviewState};
use thegn_core::forge::{Forge, ForgeError, PrDepth, PrRef};
use thegn_core::remote::GitLoc;
use thegn_core::store::CacheStore;
use thegn_core::{msg, outln};

use crate::cmd::{confirm, resolve_worktree};

/// PR subcommands, mirroring the user-facing half of the legacy `PrAction`
/// (the plugin-only `watch` + `--json` feeds were dropped with the panel WASM).
#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// PR + checks + review state (human summary).
    Status {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
    },
    /// Create a PR for the worktree's branch.
    Create {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        draft: bool,
        #[arg(long)]
        web: bool,
        #[arg(long)]
        fill: bool,
    },
    /// Open the PR in a browser.
    Open {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
    },
    /// Approve the PR.
    Approve {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(long)]
        body: Option<String>,
    },
    /// Merge the PR.
    Merge {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(long, value_enum, default_value_t = MergeMethod::Squash)]
        method: MergeMethod,
        #[arg(long)]
        delete_branch: bool,
        #[arg(long)]
        auto: bool,
        /// Skip the confirmation prompt (required for non-interactive/CI use).
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Re-run failed checks.
    RerunChecks {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
    },
    /// Print the PR's reviews as JSON.
    Reviews {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
    },
    /// Post a PR-level comment.
    Comment {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(long)]
        body: String,
    },
    /// Submit a review (approve / request-changes / comment).
    Review {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(long, value_enum)]
        state: ReviewState,
        /// Required for request-changes / comment.
        #[arg(long)]
        body: Option<String>,
    },
    /// Print the PR's unified diff (or `--json` for the parsed structure).
    Diff {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        #[arg(long)]
        json: bool,
    },
    /// Mark the PR ready for review (or `--undo` back to draft).
    Ready {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        /// Convert the PR back to a draft instead of marking it ready.
        #[arg(long)]
        undo: bool,
    },
    /// Enable (or `--disable`) auto-merge for the PR.
    AutoMerge {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        /// Disable auto-merge instead of enabling it.
        #[arg(long)]
        disable: bool,
    },
    /// The PR queue: shepherd pull requests on the forge — poll them, classify
    /// what is blocking them, optionally hand a blocker to an agent, and let the
    /// forge merge them once green (`[pr_queue]`).
    Queue {
        #[command(subcommand)]
        action: super::pr_queue::Action,
    },
}

pub fn run(cfg: &thegn_core::config::Config, action: Action) -> Result<()> {
    match action {
        // The only verb needing config: the queue is configurable per repo.
        Action::Queue { action } => super::pr_queue::run(cfg, action),
        Action::Status { target } => status(target.worktree),
        Action::Create {
            target,
            title,
            body,
            base,
            draft,
            web,
            fill,
        } => create(target.worktree, title, body, base, draft, web, fill),
        Action::Open { target } => open(target.worktree),
        Action::Approve { target, body } => approve(target.worktree, body),
        Action::Merge {
            target,
            method,
            delete_branch,
            auto,
            yes,
        } => merge(target.worktree, method, delete_branch, auto, yes),
        Action::RerunChecks { target } => rerun(target.worktree),
        Action::Reviews { target } => reviews(target.worktree),
        Action::Comment { target, body } => comment(target.worktree, body),
        Action::Review {
            target,
            state,
            body,
        } => review(target.worktree, state, body),
        Action::Diff { target, json } => diff(target.worktree, json),
        Action::Ready { target, undo } => ready(target.worktree, undo),
        Action::AutoMerge { target, disable } => auto_merge(target.worktree, disable),
    }
}

/// The process's forge set — each verb routes its worktree through `for_loc`.
fn forges() -> std::sync::Arc<thegn_svc::forge::ForgeSet> {
    crate::forge_handle::get()
}

fn registered_spelling(
    resolved: &std::path::Path,
    registered: &[String],
    canonical: impl Fn(&std::path::Path) -> Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    if registered
        .iter()
        .any(|path| path == resolved.to_string_lossy().as_ref())
    {
        return None;
    }

    let target = canonical(resolved)?;
    let mut matches = registered.iter().filter(|path| {
        // Canonicalization is a best-effort identity probe; an unresolvable entry cannot match.
        canonical(std::path::Path::new(path)).as_ref() == Some(&target)
    });
    let matched = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(std::path::PathBuf::from(matched))
}

fn registered_worktree_spelling(resolved: &std::path::Path) -> Option<std::path::PathBuf> {
    use thegn_core::store::WorkspaceStore as _;

    let rows = match Db::open().and_then(|db| db.worktrees()) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::debug!(target: "thegn::pr", %error, "registered worktree spelling unavailable");
            return None;
        }
    };
    let paths = rows
        .into_iter()
        .map(|row| row.worktree)
        .filter(|path| !path.is_empty())
        .collect::<Vec<_>>();
    // Canonicalization only probes identity; a missing or inaccessible entry cannot be mapped.
    registered_spelling(resolved, &paths, |path| std::fs::canonicalize(path).ok())
}

/// The worktree a `thegn pr` verb acts on. Without `--worktree` this is the usual default; an explicit
/// `--worktree` must be a directory inside a git worktree and resolves to that worktree's root, so a
/// typo or a deleted path is refused before anything reaches the forge.
fn target_worktree(arg: Option<String>) -> Result<std::path::PathBuf> {
    let explicit = arg.is_some();
    let resolved = target_worktree_with(
        arg,
        resolve_worktree,
        thegn_core::repo::worktree_root_for_cwd,
        |path| !matches!(GitLoc::for_worktree(path), GitLoc::Local(_)),
    )?;
    Ok(if explicit {
        registered_worktree_spelling(&resolved).unwrap_or(resolved)
    } else {
        resolved
    })
}

fn target_worktree_with(
    arg: Option<String>,
    default: impl FnOnce(Option<String>) -> std::path::PathBuf,
    root_of: impl Fn(&std::path::Path) -> Option<std::path::PathBuf>,
    is_registered_remote: impl Fn(&std::path::Path) -> bool,
) -> Result<std::path::PathBuf> {
    match arg {
        None => Ok(default(None)),
        Some(raw) => {
            let path = std::path::Path::new(&raw);
            if is_registered_remote(path) {
                return Ok(std::path::PathBuf::from(raw));
            }

            let root = root_of(path).ok_or_else(|| {
                anyhow::anyhow!(
                    "--worktree {raw} is not a git worktree; nothing was sent to the forge"
                )
            })?;
            if std::fs::canonicalize(path).is_ok_and(|canonical| canonical == root) {
                Ok(std::path::PathBuf::from(raw))
            } else {
                Ok(root)
            }
        }
    }
}

/// The location a mutating verb acts on; an unreadable location refuses before any forge call.
fn mutation_loc(worktree: Option<String>, verb: &str) -> Result<GitLoc> {
    let wt = target_worktree(worktree)?;
    GitLoc::for_worktree_op(&wt, verb).map_err(anyhow::Error::msg)
}

fn status(worktree: Option<String>) -> Result<()> {
    let wt = target_worktree(worktree)?;
    let loc = GitLoc::for_worktree(&wt);
    let panel = forges()
        .for_loc(&loc)
        .pr_panel(&loc, PrRef::Current, PrDepth::Header);
    let json = serde_json::to_string(&panel).unwrap_or_default();
    if let Ok(db) = Db::open() {
        // Host-path cache key — matches the panel's reader (never `loc.path()`).
        let _ = db.put_pr_cache_if(&GitLoc::worktree_cache_key(&wt), &panel.branch, &json, None); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
    }
    print_summary(&panel);
    Ok(())
}

fn print_summary(p: &PrPanel) {
    match &p.state {
        PanelState::NoGh => outln!("forge CLI not installed (gh)"),
        PanelState::NotAuthenticated => outln!("forge not authenticated (run: gh auth login)"),
        PanelState::NoPr => outln!(
            "branch '{}': no PR yet  (create: thegn pr create)",
            thegn_core::terminal_text::display_text(&p.branch)
        ),
        PanelState::RateLimited => outln!("forge API rate limited; try again shortly"),
        PanelState::Offline => outln!("forge unreachable (network error)"),
        PanelState::Error { message } => outln!(
            "error: {}",
            thegn_core::terminal_text::display_text(message)
        ),
        PanelState::Pr(pr) => {
            let draft = if pr.is_draft { " (draft)" } else { "" };
            outln!(
                "#{} {}{}  [{}]",
                pr.number,
                thegn_core::terminal_text::display_text(&pr.title),
                draft,
                thegn_core::terminal_text::display_text(&pr.state)
            );
            outln!(
                "  checks: {} ok / {} failed / {} pending   review: {}",
                pr.checks.passed,
                pr.checks.failed,
                pr.checks.pending,
                thegn_core::terminal_text::display_text(
                    pr.review_decision.as_deref().unwrap_or("—")
                )
            );
            outln!("  {}", thegn_core::terminal_text::display_text(&pr.url));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn create(
    worktree: Option<String>,
    title: Option<String>,
    body: Option<String>,
    base: Option<String>,
    draft: bool,
    web: bool,
    fill: bool,
) -> Result<()> {
    let loc = mutation_loc(worktree, "pr create")?;
    let fill = fill || (title.is_none() && body.is_none() && !web);
    let opts = CreateOpts {
        title,
        body,
        base,
        draft,
        web,
        fill,
    };
    match forges().for_loc(&loc).create_pr(&loc, &opts) {
        Ok(out) => {
            if !out.is_empty() {
                // The forge CLI's echo is never meant for a pipe; always make it inert.
                outln!("{}", create_echo_text(&out));
            }
            msg::info("PR created");
        }
        Err(e) => msg::die(&format!("pr create failed: {}", e.describe())),
    }
    Ok(())
}

fn open(worktree: Option<String>) -> Result<()> {
    let loc = GitLoc::for_worktree(&target_worktree(worktree)?);
    if let Err(e) = forges().for_loc(&loc).open_in_browser(&loc, None) {
        msg::die(&format!("pr open failed: {}", e.describe()));
    }
    Ok(())
}

fn approve(worktree: Option<String>, body: Option<String>) -> Result<()> {
    let loc = mutation_loc(worktree, "pr approve")?;
    let registry = forges();
    let forge = registry.for_loc(&loc);
    let pr = match forge.pr_status(&loc, PrRef::Current) {
        Ok(pr) => pr,
        Err(e) => msg::die(&format!(
            "pr approve failed: could not read the PR: {}",
            e.describe()
        )),
    };
    match review_reviewed_head(
        forge,
        &loc,
        &ReviewedPr {
            number: pr.number,
            head: &pr.head_ref_oid,
        },
        ReviewState::Approve,
        body.as_deref(),
    ) {
        Ok(()) => msg::info(&format!(
            "PR #{} approved at {}",
            pr.number,
            pr.head_ref_oid.chars().take(12).collect::<String>()
        )),
        Err(e) => msg::die(&format!("pr approve failed: {}", e.describe())),
    }
    Ok(())
}

fn merge(
    worktree: Option<String>,
    method: MergeMethod,
    delete_branch: bool,
    auto: bool,
    yes: bool,
) -> Result<()> {
    let loc = mutation_loc(worktree, "pr merge")?;
    let forges = forges();
    let forge = forges.for_loc(&loc);
    let pr = match forge.pr_status(&loc, PrRef::Current) {
        Ok(pr) => pr,
        Err(e) => msg::die(&format!(
            "pr merge failed: could not read the PR: {}",
            e.describe()
        )),
    };
    let short_head = pr.head_ref_oid.chars().take(12).collect::<String>();
    // Confirmation is required unless `--yes` is passed. Without a TTY (CI /
    // piped scripts) a stdin prompt can't be answered, so refuse with a
    // non-zero exit rather than silently cancelling and reporting success —
    // scripts branch on the exit code.
    if !yes {
        let prompt = format!("Merge PR #{} at {} ({method:?})?", pr.number, short_head);
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            anyhow::bail!("{prompt} refusing to merge without confirmation — pass --yes");
        }
        if !confirm(&prompt) {
            anyhow::bail!("merge cancelled");
        }
    }
    let outcome = merge_reviewed_head(
        forge,
        &loc,
        &ReviewedPr {
            number: pr.number,
            head: &pr.head_ref_oid,
        },
        method,
        delete_branch,
        auto,
    );
    match merge_outcome_text(&outcome) {
        Ok(text) => msg::info(&text),
        Err(text) => msg::die(&format!("pr merge failed: {text}")),
    }
    Ok(())
}

pub(crate) struct ReviewedPr<'a> {
    pub number: u64,
    pub head: &'a str,
}

pub(crate) fn merge_reviewed_head(
    forge: &dyn Forge,
    loc: &GitLoc,
    reviewed: &ReviewedPr<'_>,
    method: MergeMethod,
    delete_branch: bool,
    auto: bool,
) -> thegn_core::pr_merge_outcome::MergeOutcome {
    use thegn_core::pr_merge_outcome::{MergeOutcome, classify_merge};

    if reviewed.number == 0
        || !matches!(reviewed.head.len(), 40 | 64)
        || !reviewed.head.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return MergeOutcome::Rejected("PR head unknown; refresh before merging".into());
    }

    let pr = PrRef::Number(reviewed.number);
    let result = forge.merge_pr(loc, pr, method, delete_branch, Some(reviewed.head), auto);
    let after = match forge.pr_status(loc, pr) {
        Ok(status) if status.number == reviewed.number => Some(status),
        Ok(_) | Err(_) => None,
    };
    classify_merge(!auto, &result, after.as_ref(), Some(reviewed.head))
}

/// Re-attest the displayed PR number and head before submitting a review.
/// The review is pinned to the displayed head, so a later push cannot receive it.
pub(crate) fn review_reviewed_head(
    forge: &dyn Forge,
    loc: &GitLoc,
    reviewed: &ReviewedPr<'_>,
    state: ReviewState,
    body: Option<&str>,
) -> std::result::Result<(), ForgeError> {
    if reviewed.number == 0
        || !matches!(reviewed.head.len(), 40 | 64)
        || !reviewed.head.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ForgeError::Other(
            "PR head unknown; refresh before reviewing".into(),
        ));
    }

    let pr = PrRef::Number(reviewed.number);
    let current = forge.pr_status(loc, pr)?;
    if current.number != reviewed.number {
        return Err(ForgeError::Other(format!(
            "forge returned PR #{} for #{}; nothing was submitted",
            current.number, reviewed.number
        )));
    }
    if !current.head_ref_oid.eq_ignore_ascii_case(reviewed.head) {
        let old = reviewed.head.chars().take(12).collect::<String>();
        let new = current.head_ref_oid.chars().take(12).collect::<String>();
        return Err(ForgeError::Other(format!(
            "PR #{} moved from {old} to {new} since it was shown; refresh and review again — nothing was submitted",
            reviewed.number
        )));
    }
    forge.submit_review(loc, pr, state, body, Some(reviewed.head))
}

pub(crate) fn merge_outcome_text(
    outcome: &thegn_core::pr_merge_outcome::MergeOutcome,
) -> std::result::Result<String, String> {
    use thegn_core::pr_merge_outcome::MergeOutcome;

    match outcome {
        MergeOutcome::Confirmed => Ok("PR merged".into()),
        MergeOutcome::Requested => Ok("merge requested; the forge has not confirmed it yet".into()),
        MergeOutcome::AutoMergeArmed => {
            Ok("auto-merge armed; the forge merges when its rules allow".into())
        }
        MergeOutcome::Queued => Ok("queued in the forge's merge queue; not merged yet".into()),
        MergeOutcome::StaleHead { observed } => Err(format!(
            "PR head moved to {} after it was reviewed; nothing was merged. Refresh and confirm again",
            observed.chars().take(12).collect::<String>()
        )),
        MergeOutcome::Closed => Err("PR is closed on the forge; nothing was merged".into()),
        MergeOutcome::Rejected(reason) => Err(format!("merge refused: {reason}")),
        MergeOutcome::Unknown(reason) => Err(format!(
            "merge result unknown ({reason}); check the PR before retrying"
        )),
    }
}

fn rerun(worktree: Option<String>) -> Result<()> {
    let loc = mutation_loc(worktree, "pr rerun-checks")?;
    match forges().for_loc(&loc).rerun_failed(&loc, PrRef::Current) {
        Ok(0) => msg::info("no failed checks to re-run"),
        Ok(n) => msg::info(&format!("re-ran {n} failed workflow run(s)")),
        Err(e) => msg::die(&format!("pr rerun-checks failed: {}", e.describe())),
    }
    Ok(())
}

fn reviews(worktree: Option<String>) -> Result<()> {
    let loc = GitLoc::for_worktree(&target_worktree(worktree)?);
    match forges().for_loc(&loc).reviews_json(&loc) {
        Ok(json) => outln!("{}", reviews_json_text(&json, stdout_is_terminal())),
        Err(e) => msg::die(&format!("pr reviews failed: {}", e.describe())),
    }
    Ok(())
}

fn comment(worktree: Option<String>, body: String) -> Result<()> {
    let loc = mutation_loc(worktree, "pr comment")?;
    match forges().for_loc(&loc).comment(&loc, PrRef::Current, &body) {
        Ok(()) => msg::info("comment posted"),
        Err(e) => msg::die(&format!("pr comment failed: {}", e.describe())),
    }
    Ok(())
}

fn review(worktree: Option<String>, state: ReviewState, body: Option<String>) -> Result<()> {
    let loc = mutation_loc(worktree, "pr review")?;
    let registry = forges();
    let forge = registry.for_loc(&loc);
    let pr = match forge.pr_status(&loc, PrRef::Current) {
        Ok(pr) => pr,
        Err(e) => msg::die(&format!(
            "pr review failed: could not read the PR: {}",
            e.describe()
        )),
    };
    match review_reviewed_head(
        forge,
        &loc,
        &ReviewedPr {
            number: pr.number,
            head: &pr.head_ref_oid,
        },
        state,
        body.as_deref(),
    ) {
        Ok(()) => msg::info(&format!(
            "review submitted on PR #{} at {}",
            pr.number,
            pr.head_ref_oid.chars().take(12).collect::<String>()
        )),
        Err(e) => msg::die(&format!("pr review failed: {}", e.describe())),
    }
    Ok(())
}

fn diff(worktree: Option<String>, json: bool) -> Result<()> {
    let loc = GitLoc::for_worktree(&target_worktree(worktree)?);
    if json {
        match forges().for_loc(&loc).pr_diff(&loc, PrRef::Current) {
            Ok(d) => {
                let json = serde_json::to_string_pretty(&d).unwrap_or_default();
                outln!("{}", diff_json_text(&json, stdout_is_terminal()));
            }
            Err(e) => msg::die(&format!("pr diff failed: {}", e.describe())),
        }
    } else {
        // Raw unified diff text from the forge.
        match forges().for_loc(&loc).pr_diff_raw(&loc, PrRef::Current) {
            // Piped output bypasses the sanitizer so `git apply` gets the raw diff.
            Ok(raw) => outln!("{}", raw_diff_text(&raw, stdout_is_terminal())),
            Err(e) => msg::die(&format!("pr diff failed: {}", e.describe())),
        }
    }
    Ok(())
}

fn stdout_is_terminal() -> bool {
    std::io::IsTerminal::is_terminal(&std::io::stdout())
}

/// The create command's echo is always intended for people, never a data pipe.
fn create_echo_text(text: &str) -> std::borrow::Cow<'_, str> {
    thegn_core::terminal_text::display_text(text)
}

/// Keep forge JSON parseable and lossless while escaping terminal-sensitive
/// string values. Structural whitespace remains unchanged.
fn reviews_json_text(text: &str, terminal: bool) -> std::borrow::Cow<'_, str> {
    if terminal {
        thegn_core::pipeline_report::json_terminal_safe(text)
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

fn diff_json_text(text: &str, terminal: bool) -> std::borrow::Cow<'_, str> {
    reviews_json_text(text, terminal)
}

/// Raw unified diff output bypasses the sanitizer when piped so it remains
/// usable as patch input; terminal output is rendered as safe text.
fn raw_diff_text(text: &str, terminal: bool) -> std::borrow::Cow<'_, str> {
    if terminal {
        thegn_core::terminal_text::log_text(text)
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

fn ready(worktree: Option<String>, undo: bool) -> Result<()> {
    let loc = mutation_loc(worktree, "pr ready")?;
    // `undo` converts the PR back to a draft; otherwise mark it ready.
    match forges().for_loc(&loc).set_draft(&loc, PrRef::Current, undo) {
        Ok(()) if undo => msg::info("PR converted to draft"),
        Ok(()) => msg::info("PR marked as ready for review"),
        Err(e) => msg::die(&format!("pr ready failed: {}", e.describe())),
    }
    Ok(())
}

fn auto_merge(worktree: Option<String>, disable: bool) -> Result<()> {
    let loc = mutation_loc(worktree, "pr auto-merge")?;
    match forges()
        .for_loc(&loc)
        .set_auto_merge(&loc, PrRef::Current, !disable, MergeMethod::Squash)
    {
        Ok(()) if disable => msg::info("auto-merge disabled"),
        Ok(()) => msg::info("auto-merge enabled"),
        Err(e) => msg::die(&format!("pr auto-merge failed: {}", e.describe())),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ReviewedPr, create_echo_text, diff_json_text, merge_outcome_text, merge_reviewed_head,
        raw_diff_text, review_reviewed_head, reviews_json_text, target_worktree_with,
    };
    use std::path::PathBuf;
    use std::sync::Mutex;
    use thegn_core::forge::model::{MergeMethod, PrHeader, PrStatus, ReviewState};
    use thegn_core::forge::{Forge, ForgeCaps, ForgeError, PrRef};

    use thegn_core::remote::GitLoc;
    use thegn_core::seam::{Availability, Probe, ProbeReport};

    fn resolve_local_target(arg: Option<String>) -> anyhow::Result<PathBuf> {
        target_worktree_with(
            arg,
            super::resolve_worktree,
            thegn_core::repo::worktree_root_for_cwd,
            |_| false,
        )
    }

    struct FakeForge {
        result: Mutex<std::result::Result<(), ForgeError>>,
        after: Mutex<std::result::Result<PrStatus, ForgeError>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeForge {
        fn new(
            result: std::result::Result<(), ForgeError>,
            after: std::result::Result<PrStatus, ForgeError>,
        ) -> Self {
            Self {
                result: Mutex::new(result),
                after: Mutex::new(after),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Probe for FakeForge {
        fn probe(&self) -> ProbeReport {
            ProbeReport::new("forge", "fake", Availability::Ready)
        }
    }

    impl Forge for FakeForge {
        fn id(&self) -> &'static str {
            "fake"
        }

        fn caps(&self) -> ForgeCaps {
            ForgeCaps::ALL
        }

        fn repo_ref(&self, _: &GitLoc) -> Option<thegn_core::forge::RepoRef> {
            None
        }

        fn pr_status(&self, _: &GitLoc, pr: PrRef) -> std::result::Result<PrStatus, ForgeError> {
            self.calls.lock().unwrap().push(format!("status {pr:?}"));
            self.after.lock().unwrap().clone()
        }

        fn pr_list(&self, _: &GitLoc, _: usize) -> std::result::Result<Vec<PrHeader>, ForgeError> {
            Ok(Vec::new())
        }

        fn merge_pr(
            &self,
            _: &GitLoc,
            pr: PrRef,
            method: MergeMethod,
            delete_branch: bool,
            expected_head: Option<&str>,
            auto: bool,
        ) -> std::result::Result<(), ForgeError> {
            self.calls.lock().unwrap().push(format!(
                "merge {pr:?} {method:?} {delete_branch} {expected_head:?} {auto}"
            ));
            self.result.lock().unwrap().clone()
        }

        fn submit_review(
            &self,
            _: &GitLoc,
            pr: PrRef,
            state: ReviewState,
            body: Option<&str>,
            expected_head: Option<&str>,
        ) -> std::result::Result<(), ForgeError> {
            self.calls.lock().unwrap().push(format!(
                "review {pr:?} {state:?} {body:?} {expected_head:?}"
            ));
            self.result.lock().unwrap().clone()
        }
    }

    fn status(number: u64, state: &str, head: &str) -> PrStatus {
        PrStatus {
            number,
            state: state.into(),
            head_ref_oid: head.into(),
            ..PrStatus::default()
        }
    }

    fn loc() -> GitLoc {
        GitLoc::Local(std::path::PathBuf::from("/tmp/pr-merge-reviewed-head"))
    }

    fn reviewed(number: u64) -> ReviewedPr<'static> {
        ReviewedPr {
            number,
            head: "0123456789abcdef0123456789abcdef01234567",
        }
    }

    #[test]
    fn review_reviewed_head_submits_by_number_when_the_head_matches() {
        let forge = FakeForge::new(Ok(()), Ok(status(7, "OPEN", reviewed(7).head)));
        assert!(
            review_reviewed_head(&forge, &loc(), &reviewed(7), ReviewState::Approve, None,).is_ok()
        );
        assert_eq!(
            forge.calls(),
            vec![
                "status Number(7)",
                "review Number(7) Approve None Some(\"0123456789abcdef0123456789abcdef01234567\")"
            ]
        );
    }

    #[test]
    fn review_reviewed_head_pins_the_reviewed_head_for_every_state() {
        for (state, body) in [
            (ReviewState::Approve, None),
            (ReviewState::RequestChanges, Some("please revise")),
            (ReviewState::Comment, Some("note")),
        ] {
            let forge = FakeForge::new(Ok(()), Ok(status(7, "OPEN", reviewed(7).head)));
            assert!(review_reviewed_head(&forge, &loc(), &reviewed(7), state, body).is_ok());
            assert_eq!(
                forge.calls(),
                vec![
                    "status Number(7)".to_owned(),
                    format!(
                        "review Number(7) {state:?} {body:?} Some(\"{}\")",
                        reviewed(7).head
                    )
                ]
            );
        }
    }

    #[test]
    fn review_reviewed_head_refuses_a_moved_head_without_submitting() {
        let forge = FakeForge::new(
            Ok(()),
            Ok(status(
                7,
                "OPEN",
                "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
            )),
        );
        let error = review_reviewed_head(&forge, &loc(), &reviewed(7), ReviewState::Approve, None)
            .unwrap_err();
        assert!(error.describe().contains("abcdefabcdef"));
        assert!(error.describe().contains("nothing was submitted"));
        assert_eq!(forge.calls(), vec!["status Number(7)"]);
    }

    #[test]
    fn review_reviewed_head_refuses_unknown_head_without_calling_the_forge() {
        for head in ["", "1234567", "0123456789abcdef0123456789abcdef0123456g"] {
            let forge = FakeForge::new(Ok(()), Ok(status(7, "OPEN", head)));
            let reviewed = ReviewedPr { number: 7, head };
            assert!(
                review_reviewed_head(&forge, &loc(), &reviewed, ReviewState::Approve, None,)
                    .is_err()
            );
            assert!(forge.calls().is_empty());
        }
        let forge = FakeForge::new(Ok(()), Ok(status(0, "OPEN", reviewed(0).head)));
        assert!(
            review_reviewed_head(&forge, &loc(), &reviewed(0), ReviewState::Approve, None,)
                .is_err()
        );
        assert!(forge.calls().is_empty());
    }

    #[test]
    fn review_reviewed_head_refuses_a_different_pr_number() {
        let forge = FakeForge::new(Ok(()), Ok(status(8, "OPEN", reviewed(7).head)));
        let error = review_reviewed_head(&forge, &loc(), &reviewed(7), ReviewState::Approve, None)
            .unwrap_err();
        assert!(error.describe().contains("PR #8 for #7"));
        assert!(error.describe().contains("nothing was submitted"));
        assert_eq!(forge.calls(), vec!["status Number(7)"]);
    }

    #[test]
    fn merge_reviewed_head_passes_the_pr_number_and_expected_head() {
        let forge = FakeForge::new(Ok(()), Ok(status(7, "MERGED", reviewed(7).head)));
        let outcome = merge_reviewed_head(
            &forge,
            &loc(),
            &reviewed(7),
            MergeMethod::Squash,
            true,
            false,
        );
        assert_eq!(
            forge.calls(),
            vec![
                "merge Number(7) Squash true Some(\"0123456789abcdef0123456789abcdef01234567\") false",
                "status Number(7)"
            ]
        );
        assert_eq!(
            outcome,
            thegn_core::pr_merge_outcome::MergeOutcome::Confirmed
        );
    }

    #[test]
    fn moved_head_is_stale_and_never_reported_merged() {
        let forge = FakeForge::new(
            Err(ForgeError::Other("head mismatch".into())),
            Ok(status(
                7,
                "OPEN",
                "abcdefabcdefabcdefabcdefabcdefabcdefabcd",
            )),
        );
        let outcome = merge_reviewed_head(
            &forge,
            &loc(),
            &reviewed(7),
            MergeMethod::Squash,
            false,
            false,
        );
        assert!(matches!(
            &outcome,
            thegn_core::pr_merge_outcome::MergeOutcome::StaleHead { .. }
        ));
        let text = merge_outcome_text(&outcome).unwrap_err();
        assert!(text.contains("abcdefabcdef"), "{text}");
        assert!(text.contains("nothing was merged"), "{text}");
    }

    #[test]
    fn unknown_or_short_head_refuses_without_calling_the_forge() {
        for head in ["", "1234567", "0123456789abcdef0123456789abcdef0123456g"] {
            let forge = FakeForge::new(Ok(()), Ok(status(7, "MERGED", head)));
            let reviewed = ReviewedPr { number: 7, head };
            assert!(matches!(
                merge_reviewed_head(&forge, &loc(), &reviewed, MergeMethod::Squash, false, false),
                thegn_core::pr_merge_outcome::MergeOutcome::Rejected(_)
            ));
            assert!(forge.calls().is_empty());
        }
        let forge = FakeForge::new(Ok(()), Ok(status(0, "MERGED", reviewed(0).head)));
        assert!(matches!(
            merge_reviewed_head(
                &forge,
                &loc(),
                &reviewed(0),
                MergeMethod::Squash,
                false,
                false
            ),
            thegn_core::pr_merge_outcome::MergeOutcome::Rejected(_)
        ));
        assert!(forge.calls().is_empty());
    }

    #[test]
    fn armed_and_requested_are_not_reported_merged() {
        let forge = FakeForge::new(Ok(()), Ok(status(7, "OPEN", reviewed(7).head)));
        let armed = merge_reviewed_head(
            &forge,
            &loc(),
            &reviewed(7),
            MergeMethod::Squash,
            false,
            true,
        );
        assert_eq!(
            merge_outcome_text(&armed).unwrap(),
            "auto-merge armed; the forge merges when its rules allow"
        );

        let forge = FakeForge::new(Ok(()), Ok(status(7, "OPEN", reviewed(7).head)));
        let requested = merge_reviewed_head(
            &forge,
            &loc(),
            &reviewed(7),
            MergeMethod::Squash,
            false,
            false,
        );
        assert_eq!(
            merge_outcome_text(&requested).unwrap(),
            "merge requested; the forge has not confirmed it yet"
        );
    }

    #[test]
    fn a_pr_closed_during_the_merge_is_reported_closed() {
        for auto in [false, true] {
            let forge = FakeForge::new(Ok(()), Ok(status(7, "CLOSED", reviewed(7).head)));
            let outcome = merge_reviewed_head(
                &forge,
                &loc(),
                &reviewed(7),
                MergeMethod::Squash,
                false,
                auto,
            );
            assert_eq!(outcome, thegn_core::pr_merge_outcome::MergeOutcome::Closed);
            assert_eq!(
                merge_outcome_text(&outcome).unwrap_err(),
                "PR is closed on the forge; nothing was merged"
            );
        }
    }

    #[test]
    fn confirmed_merge_reads_merged() {
        let forge = FakeForge::new(Ok(()), Ok(status(7, "MERGED", reviewed(7).head)));
        let outcome = merge_reviewed_head(
            &forge,
            &loc(),
            &reviewed(7),
            MergeMethod::Squash,
            false,
            false,
        );
        assert_eq!(
            outcome,
            thegn_core::pr_merge_outcome::MergeOutcome::Confirmed
        );
        assert_eq!(merge_outcome_text(&outcome).unwrap(), "PR merged");
    }

    #[test]
    fn offline_merge_without_a_read_is_unknown() {
        let forge = FakeForge::new(Err(ForgeError::Offline), Err(ForgeError::Offline));
        let outcome = merge_reviewed_head(
            &forge,
            &loc(),
            &reviewed(7),
            MergeMethod::Squash,
            false,
            false,
        );
        assert!(matches!(
            &outcome,
            thegn_core::pr_merge_outcome::MergeOutcome::Unknown(_)
        ));
        assert!(
            merge_outcome_text(&outcome)
                .unwrap_err()
                .contains("check the PR")
        );
    }

    #[test]
    fn a_follow_up_read_of_another_pr_is_not_evidence() {
        let forge = FakeForge::new(Ok(()), Ok(status(8, "MERGED", reviewed(7).head)));
        let outcome = merge_reviewed_head(
            &forge,
            &loc(),
            &reviewed(7),
            MergeMethod::Squash,
            false,
            false,
        );
        assert_eq!(
            outcome,
            thegn_core::pr_merge_outcome::MergeOutcome::Requested
        );
        assert_eq!(
            forge.calls().last().map(String::as_str),
            Some("status Number(7)")
        );
    }

    #[test]
    fn explicit_worktree_outside_any_repository_is_refused_before_the_forge() {
        let result = target_worktree_with(
            Some("/definitely/not/here".into()),
            |_| panic!("default must not run"),
            |_| None,
            |_| false,
        );
        let error = result.expect_err("an explicit non-repository path must be refused");
        assert!(error.to_string().contains("is not a git worktree"));

        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing");
        assert!(resolve_local_target(Some(missing.display().to_string())).is_err());
    }

    #[test]
    fn registered_remote_missing_path_is_kept_and_unregistered_missing_path_is_refused() {
        let remote = std::path::PathBuf::from("/registered/provider/worktree");
        let unregistered = std::path::PathBuf::from("/unregistered/missing/worktree");
        let cases = [(&remote, true), (&unregistered, false)];

        for (path, accepted) in cases {
            let result = target_worktree_with(
                Some(path.display().to_string()),
                |_| panic!("default must not run"),
                |_| None,
                |candidate| candidate == remote.as_path(),
            );

            if accepted {
                assert_eq!(result.unwrap(), path.clone());
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates a real Git repository for the worktree resolver regression"
    )]
    fn explicit_nested_directory_targets_its_worktree_root() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let output = thegn_core::util::git_cmd(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let nested = repo.join("sub/dir");
        std::fs::create_dir_all(&nested).unwrap();

        let resolved = resolve_local_target(Some(nested.display().to_string())).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&repo).unwrap());

        let explicit_root = repo.display().to_string();
        let resolved_root = resolve_local_target(Some(explicit_root.clone())).unwrap();
        assert_eq!(resolved_root, PathBuf::from(explicit_root));
    }

    #[test]
    fn registered_spelling_maps_a_symlink_to_the_registered_path() {
        let registered = vec!["/data/wt".to_owned()];
        let resolved =
            super::registered_spelling(std::path::Path::new("/home/u/link"), &registered, |path| {
                match path.to_str() {
                    Some("/home/u/link") | Some("/data/wt") => Some(PathBuf::from("/data/wt")),
                    _ => None,
                }
            });
        assert_eq!(resolved, Some(PathBuf::from("/data/wt")));

        let registered = vec!["/home/u/link".to_owned()];
        let nested =
            super::registered_spelling(std::path::Path::new("/data/wt"), &registered, |path| {
                match path.to_str() {
                    Some("/data/wt") | Some("/home/u/link") => Some(PathBuf::from("/data/wt")),
                    _ => None,
                }
            });
        assert_eq!(nested, Some(PathBuf::from("/home/u/link")));
    }

    #[test]
    fn registered_spelling_keeps_an_already_registered_path() {
        let registered = vec!["/data/wt".to_owned()];
        let resolved =
            super::registered_spelling(std::path::Path::new("/data/wt"), &registered, |_| {
                panic!("canonicalization is unnecessary for an already-registered path")
            });
        assert_eq!(resolved, None);
    }

    #[test]
    fn registered_spelling_is_none_for_an_unregistered_or_ambiguous_root() {
        let registered = vec!["/data/other".to_owned()];
        let unregistered =
            super::registered_spelling(std::path::Path::new("/data/wt"), &registered, |path| {
                match path.to_str() {
                    Some("/data/wt") => Some(PathBuf::from("/data/wt")),
                    _ => None,
                }
            });
        assert_eq!(unregistered, None);

        let registered = vec!["/data/wt".to_owned(), "/home/u/link".to_owned()];
        let ambiguous =
            super::registered_spelling(std::path::Path::new("/resolved/wt"), &registered, |path| {
                match path.to_str() {
                    Some("/resolved/wt") | Some("/data/wt") | Some("/home/u/link") => {
                        Some(PathBuf::from("/data/wt"))
                    }
                    _ => None,
                }
            });
        assert_eq!(ambiguous, None);
    }

    #[test]
    fn no_worktree_flag_keeps_the_default_resolution() {
        let resolved = target_worktree_with(
            None,
            |_| PathBuf::from("/default"),
            |_| panic!("root_of must not run"),
            |_| panic!("is_registered_remote must not run"),
        )
        .unwrap();
        assert_eq!(resolved, PathBuf::from("/default"));
    }
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates an isolated git worktree fixture"
    )]
    fn mutation_loc_refuses_when_the_location_is_unreadable() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let output = thegn_core::util::git_cmd(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn/thegn.db")).unwrap();
        let result = super::mutation_loc(Some(repo.display().to_string()), "pr merge");
        assert!(matches!(result, Err(error) if format!("{error:#}").contains("pr merge refused")));
    }

    #[test]
    fn status_only_seeds_a_missing_pr_cache_row() {
        // `thegn pr status` emits no PR events, so it must never move a row the
        // producers diff against: insert-if-absent only (THE-2214).
        let src = include_str!("pr.rs");
        let start = src.find("fn status(").unwrap();
        let end = start + src[start..].find("fn print_summary(").unwrap();
        let body = &src[start..end];
        assert!(body.contains(".put_pr_cache_if("));
        assert!(body.contains("&json, None)"));
        assert!(!body.contains(".put_pr_cache("));
    }

    #[test]
    fn raw_diff_terminal_output_is_safe_and_piped_output_is_exact() {
        let diff = "+title \u{1b}]52;c;cHduZWQ=\u{7}\n+\u{1b}]0;owned\u{7}\r\n\tctx\n";
        let shown = raw_diff_text(diff, true);
        assert!(!shown.contains('\u{1b}'), "{shown:?}");
        assert!(!shown.contains('\u{7}'), "{shown:?}");
        assert!(shown.contains("^[]52;c;"), "{shown:?}");
        assert!(
            shown.contains("\r\n\tctx\n"),
            "line structure is kept: {shown:?}"
        );
        assert_eq!(raw_diff_text(diff, false), diff);
    }

    #[test]
    fn reviews_and_json_diff_escape_terminal_characters_losslessly() {
        let value = serde_json::json!({
            "review": "a\u{9b}b\u{202e}c",
            "nested": {"note": "line\nfeed"},
        });
        let json = serde_json::to_string_pretty(&value).unwrap();
        for rendered in [reviews_json_text(&json, true), diff_json_text(&json, true)] {
            assert!(rendered.contains("{\n"));
            assert!(rendered.contains("\\n"));
            assert!(rendered.contains("\\u009b"));
            assert!(rendered.contains("\\u202e"));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&rendered).unwrap(),
                value
            );
        }
        assert_eq!(reviews_json_text(&json, false), json);
        assert_eq!(diff_json_text(&json, false), json);
    }

    #[test]
    fn create_echo_is_safe_even_when_stdout_is_piped() {
        let echo = "created \u{1b}]52;c;clipboard\u{7} \u{202e}PR";
        let shown = create_echo_text(echo);
        assert!(
            !shown
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive)
        );
        assert!(!shown.contains('\u{1b}'));
        assert!(!shown.contains('\u{202e}'));
    }

    #[test]
    fn forge_output_commands_use_their_boundary_helpers() {
        let source = include_str!("pr.rs");
        let create_start = source.find("fn create(").unwrap();
        let create_end = create_start + source[create_start..].find("fn open(").unwrap();
        assert!(source[create_start..create_end].contains("create_echo_text(&out)"));

        let reviews_start = source.find("fn reviews(").unwrap();
        let reviews_end = reviews_start + source[reviews_start..].find("fn comment(").unwrap();
        assert!(source[reviews_start..reviews_end].contains("reviews_json_text(&json"));

        let diff_start = source.find("fn diff(").unwrap();
        let diff_end = diff_start + source[diff_start..].find("fn stdout_is_terminal(").unwrap();
        let diff_body = &source[diff_start..diff_end];
        assert!(diff_body.contains("diff_json_text(&json"));
        assert!(diff_body.contains("raw_diff_text(&raw"));
    }
}
