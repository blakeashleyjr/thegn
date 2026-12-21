//! `thegn pr queue` — the PR queue namespace.
//!
//! Queue pull requests (`add`) and shepherd them (`drain`): each queued PR is
//! refreshed from the forge, classified, and — where configured — handed to an
//! agent in its own worktree. A PR that satisfies every gate is merged by the
//! forge's own auto-merge (or directly, if you asked for that).
//!
//! The team-mode counterpart to `thegn merge`, and deliberately the same shape.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::db::{Db, PrQueueRow, PrRebind};
use thegn_core::db_pr_agent_outcome::PrAgentOutcomeRecord;
use thegn_core::outln;
use thegn_core::store::{PrRemoval, WorktreeAuxStore};

use crate::integrate;
use crate::pr_driver::{self, PrItem, PrStep};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Show the PR queue for this repo.
    List {
        /// Emit one JSON array instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Queue a pull request.
    Add {
        /// PR number. Omit to use the pull request for the current worktree's
        /// branch — the common case from inside a checkout.
        #[arg(long)]
        pr: Option<u64>,
        /// The worktree the PR belongs to (default: the current one). A queued
        /// PR without a worktree is watched but cannot be agent-fixed.
        #[arg(long)]
        worktree: Option<String>,
    },
    /// Explicitly re-authorize a queued PR identity or checkout.
    Rebind {
        #[arg(long)]
        pr: u64,
        #[arg(long, conflicts_with = "no_worktree")]
        worktree: Option<String>,
        #[arg(long)]
        no_worktree: bool,
    },
    /// Remove a pull request from the queue.
    Rm {
        /// PR number.
        number: u64,
    },
    /// Empty the queue for this repo.
    Clear,
    /// One refresh pass: classify every queued PR and act on it.
    Drain {
        /// Emit a JSON summary instead of the human log.
        #[arg(long)]
        json: bool,
    },
    /// Print the queue's current state as a one-line summary.
    Status {
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    // `enabled` is checked against the REPO-resolved table, so
    // `[workspace.<slug>] pr_queue.enabled` can turn the queue on for one repo
    // and leave it off everywhere else. Without a repo root, fall back to the
    // global table rather than refusing outright.
    let root = repo_root().ok();
    // THE-515: report a refused trusted overlay as itself; read/cleanup verbs
    // keep working, the forge-driving ones stop.
    if let Some(root) = &root
        && let Some(refusal) = cfg.workspace_overlay_refusal(root)
    {
        if matches!(
            action,
            Action::List { .. } | Action::Rm { .. } | Action::Clear | Action::Status { .. }
        ) {
            thegn_core::msg::warn(&format!("{}: {refusal}", root.display()));
            if !cfg.pr_queue.enabled {
                return Err(crate::public_refusal(
                    "PR queue disabled — set [pr_queue] enabled = true",
                ));
            }
        } else {
            anyhow::bail!("{}: {refusal}", root.display());
        }
    } else if !root
        .as_ref()
        .map(|root| cfg.repo_pr_queue(root).enabled)
        .unwrap_or(cfg.pr_queue.enabled)
    {
        return Err(crate::public_refusal(
            "PR queue is disabled — set [pr_queue] enabled = true (or \
             [workspace.<slug>.pr_queue] enabled = true for just this repo)",
        ));
    }
    match action {
        Action::List { json } => list(json),
        Action::Add { pr, worktree } => add(cfg, pr, worktree),
        Action::Rebind {
            pr,
            worktree,
            no_worktree,
        } => rebind(pr, worktree, no_worktree),
        Action::Rm { number } => rm(number),
        Action::Clear => clear(),
        Action::Drain { json } => drain(cfg, json),
        Action::Status { json } => status(json),
    }
}

/// The repo root (main checkout) reachable from the cwd.
fn repo_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    integrate::main_checkout(&cwd).context("not inside a git repository")
}

fn rows(root: &Path) -> Result<Vec<PrQueueRow>> {
    let db = Db::open()?;
    pr_driver::rows_for_repo(&db, root)
}

fn list(json: bool) -> Result<()> {
    let root = repo_root()?;
    let db = Db::open()?;
    let rows = pr_driver::rows_for_repo(&db, &root)?;
    let listed = listed_rows(&db, &rows)?;
    if json {
        return super::emit_json(&listed);
    }
    if listed.is_empty() {
        outln!("PR queue is empty.");
        return Ok(());
    }
    for entry in &listed {
        let r = entry.row;
        // `detail` carries the refusal wording when one was recorded; fall back
        // to the typed refusal so a row that was never refreshed still explains
        // itself instead of reading as an unexplained hold.
        let detail = r
            .headless_hold_reason()
            .map(str::to_owned)
            .or_else(|| {
                r.detail
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| r.admission_refusal.as_ref().map(ToString::to_string))
            .unwrap_or_default();
        let wt = match r.worktree.as_deref() {
            Some(w) if !w.is_empty() => format!(" ({w})"),
            _ => " (no worktree)".to_string(),
        };
        outln!(
            "#{:<6} {} {}{}{}{}",
            r.number,
            r.status,
            thegn_core::pipeline_report::display_fit(&r.branch, 18),
            wt,
            if detail.is_empty() && r.headless_hold_code().is_none() {
                String::new()
            } else {
                let code = r
                    .headless_hold_code()
                    .map(|code| format!("[{}] ", code.as_str()))
                    .unwrap_or_default();
                format!(
                    " — {code}{}",
                    thegn_core::terminal_text::display_text(&detail)
                )
            },
            outcome_suffix(entry.agent_outcome.as_ref())
        );
    }
    Ok(())
}

/// One `list --json` element: the queue row plus what the last agent run did to the PR head.
#[derive(serde::Serialize)]
struct ListedRow<'a> {
    #[serde(flatten)]
    row: &'a PrQueueRow,
    agent_outcome: Option<PrAgentOutcomeRecord>,
}

/// `  [last agent run: <label>]`, or empty when nothing is recorded.
fn outcome_suffix(record: Option<&PrAgentOutcomeRecord>) -> String {
    record.map_or_else(String::new, |record| {
        format!("  [last agent run: {}]", record.label)
    })
}

/// Read each row's latest-generation outcome.
fn listed_rows<'a>(db: &Db, rows: &'a [PrQueueRow]) -> Result<Vec<ListedRow<'a>>> {
    rows.iter()
        .map(|row| {
            let agent_outcome = db
                .pr_agent_outcome(&row.key)
                .context("read the PR agent outcome")?;
            Ok(ListedRow { row, agent_outcome })
        })
        .collect()
}

fn add(cfg: &Config, pr: Option<u64>, worktree: Option<String>) -> Result<()> {
    let root = repo_root()?
        .canonicalize()
        .context("canonicalize repo root")?;
    let explicit = worktree.is_some();
    let wt_path = super::resolve_worktree(worktree)
        .canonicalize()
        .context("canonicalize PR worktree")?;
    let wt = wt_path.to_string_lossy().into_owned();
    let loc = thegn_core::remote::GitLoc::from_db(&wt, None);

    // Resolve the PR: an explicit number, else whatever is open for this
    // worktree's branch.
    let forges = crate::forge_handle::get();
    let forge = forges.for_loc(&loc);
    let status = match forge.pr_status(&loc, thegn_core::forge::PrRef::from(pr)) {
        Ok(p) => p,
        Err(e) => anyhow::bail!("could not resolve a pull request: {}", e.describe()),
    };
    if thegn_core::forge::model::repo_identity_from_pr_url(&status.url).is_none() {
        anyhow::bail!(
            "could not bind PR #{}: forge returned an invalid PR URL",
            status.number
        );
    }

    let wt_main = integrate::main_checkout(&wt_path);
    let wt_branch = worktree_branch(&loc)?;
    let bound_worktree = bind_checkout(
        &root,
        &wt_path,
        explicit,
        wt_main.as_deref(),
        wt_branch.as_deref(),
        &status.head_ref_name,
    )?;

    let db = Db::open()?;
    let bound_worktree = bound_worktree
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());
    db.enqueue_bound_pr(
        &root.to_string_lossy(),
        status.number,
        bound_worktree.as_deref(),
        &status.head_ref_name,
        &status.base_ref_name,
        forge.id(),
        &status.url,
    )?;
    let _ = cfg;
    outln!(
        "Queued PR #{} ({} → {}){}.",
        status.number,
        thegn_core::terminal_text::display_text(&status.head_ref_name),
        thegn_core::terminal_text::display_text(&status.base_ref_name),
        if bound_worktree.is_some() {
            String::new()
        } else {
            " (number-only; no matching checkout bound)".to_string()
        }
    );
    Ok(())
}

fn worktree_branch(loc: &thegn_core::remote::GitLoc) -> Result<Option<String>> {
    match loc.git_text(&["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(branch) if branch.is_empty() => Ok(None),
        Ok(branch) => Ok(Some(branch)),
        Err(error) => anyhow::bail!(
            "could not read the branch of worktree {}: {error}",
            loc.path()
        ),
    }
}

fn bind_checkout(
    root: &Path,
    wt: &Path,
    explicit: bool,
    wt_main: Option<&Path>,
    wt_branch: Option<&str>,
    pr_head: &str,
) -> Result<Option<PathBuf>> {
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let canonical_wt_main =
        wt_main.map(|path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
    if canonical_wt_main.as_deref() != Some(canonical_root.as_path()) {
        let worktree_repository = wt_main
            .map(|path| format!("repository {}", path.display()))
            .unwrap_or_else(|| "an unknown repository".to_string());
        anyhow::bail!(
            "worktree {} belongs to {}, not {}",
            wt.display(),
            worktree_repository,
            root.display()
        );
    }
    if wt_branch == Some(pr_head) {
        return Ok(Some(wt.to_path_buf()));
    }
    if explicit {
        anyhow::bail!(
            "worktree {} is on branch {}, but PR head is {}",
            wt.display(),
            wt_branch.unwrap_or("unknown"),
            pr_head
        );
    }
    Ok(None)
}

fn rm(number: u64) -> Result<()> {
    let root = repo_root()?
        .canonicalize()
        .context("canonicalize repo root")?;
    let db = Db::open()?;
    let mut matches: Vec<_> = pr_driver::rows_for_repo(&db, &root)?
        .into_iter()
        .filter(|row| row.number == number)
        .collect();
    anyhow::ensure!(!matches.is_empty(), "PR #{number} is not in the queue");
    anyhow::ensure!(
        matches.len() == 1,
        "PR #{number} is ambiguous; matching queue keys: {}",
        matches
            .iter()
            .map(|row| row.key.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let key = matches.remove(0).key;
    match db.remove_pr_entry(&key)? {
        PrRemoval::Removed => outln!("Removed PR #{number} from the queue."),
        PrRemoval::AgentRunning => anyhow::bail!(
            "PR #{number} was not removed: a PR agent is running for it; remove it after the agent finishes"
        ),
        PrRemoval::Missing => anyhow::bail!("PR #{number} is no longer in the queue"),
    }
    Ok(())
}

fn rebind(number: u64, worktree: Option<String>, no_worktree: bool) -> Result<()> {
    let root = repo_root()?
        .canonicalize()
        .context("canonicalize repo root")?;
    let db = Db::open()?;
    let rows = pr_driver::rows_for_repo(&db, &root)?;
    let old = rebind_target(&rows, number)?;
    let explicit = worktree.is_some();
    let wt_path = if no_worktree {
        None
    } else {
        Some(
            super::resolve_worktree(worktree)
                .canonicalize()
                .context("canonicalize PR worktree")?,
        )
    };
    let query_path = wt_path.as_deref().unwrap_or(root.as_path());
    let loc = thegn_core::remote::GitLoc::from_db(&query_path.to_string_lossy(), None);
    let forge_handle = crate::forge_handle::get();
    let forge = forge_handle.for_loc(&loc);
    let status = forge
        .pr_status(&loc, thegn_core::forge::PrRef::Number(number))
        .map_err(|error| anyhow::anyhow!("could not resolve PR #{number}: {}", error.describe()))?;
    let wt_main = wt_path.as_deref().and_then(integrate::main_checkout);
    let wt_branch = wt_path
        .as_deref()
        .map(|path| {
            worktree_branch(&thegn_core::remote::GitLoc::from_db(
                &path.to_string_lossy(),
                None,
            ))
        })
        .transpose()?
        .flatten();
    let binding_worktree = if let Some(path) = &wt_path {
        bind_checkout(
            &root,
            path,
            explicit,
            wt_main.as_deref(),
            wt_branch.as_deref(),
            &status.head_ref_name,
        )?
        .map(|path| path.to_string_lossy().into_owned())
    } else {
        None
    };
    let old_key = old.key.clone();
    let branch = if binding_worktree.is_some() {
        wt_branch
            .clone()
            .unwrap_or_else(|| status.head_ref_name.clone())
    } else {
        status.head_ref_name.clone()
    };
    let new_key = db.rebind_pr(
        &old_key,
        &PrRebind {
            worktree: binding_worktree,
            branch,
            base_branch: status.base_ref_name,
            forge: forge.id().to_owned(),
            pr_url: status.url,
        },
    )?;
    let rebound = db
        .list_pr_queue()?
        .into_iter()
        .find(|row| row.key == new_key)
        .context("rebound PR queue row disappeared")?;
    outln!(
        "Rebound PR #{number}: {old_key} → {} (checkout generation {}).",
        new_key,
        rebound.checkout_gen
    );
    Ok(())
}

fn rebind_target(rows: &[PrQueueRow], number: u64) -> Result<&PrQueueRow> {
    let matches: Vec<_> = rows.iter().filter(|row| row.number == number).collect();
    anyhow::ensure!(
        !matches.is_empty(),
        "PR #{number} is not in the queue; add it before rebinding"
    );
    anyhow::ensure!(
        matches.len() == 1,
        "PR #{number} has multiple queue identities: {}",
        matches
            .iter()
            .map(|row| row.key.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(matches[0])
}

fn clear() -> Result<()> {
    let root = repo_root()?;
    let db = Db::open()?;
    let outcome = db.clear_pr_queue(&root.to_string_lossy())?;
    outln!("PR queue cleared ({} removed).", outcome.removed);
    if !outcome.kept_running.is_empty() {
        let kept = outcome
            .kept_running
            .iter()
            .map(|number| format!("#{number}"))
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!("kept PR {kept}: a PR agent is running for them");
    }
    Ok(())
}

fn status(json: bool) -> Result<()> {
    let root = repo_root()?;
    let rows = rows(&root)?;
    let count = |s: &str| rows.iter().filter(|r| r.status == s).count();
    let unsupported_headless = rows
        .iter()
        .filter(|row| {
            row.headless_hold_code()
                == Some(thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform)
        })
        .count();
    let blocked = rows
        .iter()
        .filter(|r| r.status.starts_with("blocked_"))
        .count();
    if json {
        return super::emit_json(&serde_json::json!({
            "total": rows.len(),
            "watching": count("watching"),
            "blocked": blocked,
            "unsupported_headless_platform": unsupported_headless,
            "agent_running": count("agent_running"),
            "ready": count("ready"),
            "needs_human": count("needs_human"),
        }));
    }
    outln!(
        "{} queued: {} watching, {} blocked ({} unsupported headless), \
         {} with an agent, {} ready, {} need a human.",
        rows.len(),
        count("watching"),
        blocked,
        unsupported_headless,
        count("agent_running"),
        count("ready"),
        count("needs_human")
    );
    Ok(())
}

fn drain(cfg: &Config, json: bool) -> Result<()> {
    let root = repo_root()?;
    let pq = cfg.repo_pr_queue(&root);
    let db = Db::open()?;

    let items: Vec<PrItem> = pr_driver::rows_for_repo(&db, &root)?
        .iter()
        // Settled rows are done with — re-queue one explicitly to look again.
        .filter(|r| !matches!(r.status.as_str(), "merged" | "closed" | "needs_human"))
        .map(PrItem::from)
        .collect();

    if items.is_empty() {
        if json {
            return super::emit_json(&drain_json(&pr_driver::PrOutcome::default()));
        }
        outln!("Nothing to do — the PR queue has no active entries.");
        return Ok(());
    }

    if !json {
        outln!(
            "Refreshing {} pull request(s){}…",
            items.len(),
            match pq.merge_mode {
                thegn_core::config::PrMergeMode::AutoMerge => " (green ⇒ the forge's auto-merge)",
                thegn_core::config::PrMergeMode::Thegn => " (green ⇒ thegn merges)",
                thegn_core::config::PrMergeMode::Ready => " (green ⇒ held at ready)",
            }
        );
    }

    // The repo's forge, by its origin host (rows also carry their forge id).
    let forges = crate::forge_handle::get();
    let loc = thegn_core::remote::GitLoc::from_db(&root.to_string_lossy(), None);
    let forge = forges.for_loc(&loc);
    let out = pr_driver::drive_queue(&pq, cfg, forge, &root, &db, items, |step: &PrStep| {
        if json {
            return;
        }
        if let Some(line) = drain_step_line(step) {
            outln!("{line}");
        }
    });

    if json {
        return super::emit_json(&drain_json(&out));
    }
    for w in &out.warnings {
        outln!("Warning: {}", thegn_core::terminal_text::display_text(w));
    }
    outln!(
        "Done: {} merged (confirmed), {} merge requested, {} auto-merge armed, {} queued, {} unknown, {} ready, {} still blocked, {} need a human, {} left the queue.",
        out.merged.len(),
        out.merge_requested.len(),
        out.auto_merge_armed.len(),
        out.queued.len(),
        out.merge_unknown.len(),
        out.ready.len(),
        out.blocked.len(),
        out.needs_human.len(),
        out.dropped.len()
    );
    Ok(())
}

/// The human log line for one drain transition, or `None` for a transient one.
/// Only settled transitions are worth a line; `merging`/`agent_running` are
/// transient and would just be noise before the outcome. The detail can carry
/// forge-supplied text (check names, PR URLs, forge errors), so it is made
/// inert the same way `list` does.
fn drain_step_line(step: &PrStep) -> Option<String> {
    if !matches!(step.status, "merged" | "ready" | "needs_human" | "closed") {
        return None;
    }
    let d = if step.detail.is_empty() {
        String::new()
    } else {
        format!(
            " — {}",
            thegn_core::terminal_text::display_text(step.detail)
        )
    };
    Some(format!("  #{} {}{}", step.number, step.status, d))
}

/// The `drain --json` document. One shape for every exit path, including the
/// empty queue — scripts must not have to special-case the common no-op.
fn drain_json(out: &pr_driver::PrOutcome) -> serde_json::Value {
    serde_json::json!({
        "confirmed": out.merged,
        "merged": out.merged,
        "merge_requested": out.merge_requested,
        "auto_merge_armed": out.auto_merge_armed,
        "queued": out.queued,
        "merge_unknown": out.merge_unknown,
        "ready": out.ready,
        "blocked": out.blocked,
        "unsupported_headless_platform": out.unsupported_headless_platform,
        "needs_human": out.needs_human,
        "dropped": out.dropped,
        // Non-fatal problems (an unreachable forge, an unresolvable agent), so a
        // scripted drain can tell "nothing to do" from "couldn't look".
        "warnings": out.warnings,
    })
}

#[cfg(test)]
mod bind_checkout_tests {
    use super::*;

    #[test]
    fn rebind_requires_an_existing_row_and_a_matching_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let wt = repo.canonicalize().unwrap();
        let loc = thegn_core::remote::GitLoc::Local(wt.clone());
        assert!(loc.git_out(&["checkout", "-b", "feat"]).is_none());
        let branch = loc.git_out(&["rev-parse", "--abbrev-ref", "HEAD"]);
        assert_eq!(branch.as_deref(), Some("feat"));
        let root = integrate::main_checkout(&wt).unwrap();
        let db = Db::open_at(&dir.path().join("queue.db")).unwrap();
        assert!(rebind_target(&db.list_pr_queue().unwrap(), 7).is_err());

        db.enqueue_pr(
            &root.to_string_lossy(),
            7,
            Some(&wt.to_string_lossy()),
            "feat",
            "main",
            "github",
        )
        .unwrap();
        let rows = db.list_pr_queue().unwrap();
        assert_eq!(rebind_target(&rows, 7).unwrap().number, 7);
        let binding = bind_checkout(&root, &wt, true, Some(&root), branch.as_deref(), "feat")
            .unwrap()
            .expect("matching checkout branch remains bound");
        assert_eq!(binding, wt);
        let row = rows.first().unwrap();
        let key = db
            .rebind_pr(
                &row.key,
                &PrRebind {
                    worktree: Some(wt.to_string_lossy().into_owned()),
                    branch: branch.unwrap(),
                    base_branch: "main".into(),
                    forge: "github".into(),
                    pr_url: "https://github.com/me/repo/pull/7".into(),
                },
            )
            .unwrap();
        let rebound = db
            .list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.key == key)
            .unwrap();
        assert_eq!(rebound.branch, "feat");
    }

    #[test]
    fn binding_requires_repo_ownership_and_matches_branch_or_is_number_only() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let root = integrate::main_checkout(&repo).unwrap();
        let wt = repo.canonicalize().unwrap();
        let wt_main = integrate::main_checkout(&wt).unwrap();
        let cases = [
            ("matching", Some(root.as_path()), Some("feat"), false, true),
            (
                "explicit mismatch",
                Some(wt_main.as_path()),
                Some("other"),
                true,
                false,
            ),
            (
                "implicit mismatch",
                Some(wt_main.as_path()),
                Some("other"),
                false,
                true,
            ),
            (
                "different repository",
                Some(Path::new("/other")),
                Some("feat"),
                false,
                false,
            ),
        ];
        for (name, wt_main, branch, explicit, succeeds) in cases {
            let result = bind_checkout(&root, &wt, explicit, wt_main, branch, "feat");
            if succeeds && branch == Some("feat") {
                assert_eq!(result.unwrap().as_deref(), Some(wt.as_path()), "{name}");
            } else if succeeds {
                assert_eq!(
                    result.unwrap(),
                    None,
                    "{name}: implicit mismatch is number-only"
                );
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(&wt.display().to_string()), "{name}: {error}");
                match name {
                    "explicit mismatch" => {
                        assert!(error.contains("other") && error.contains("feat"), "{error}");
                    }
                    "different repository" => assert!(error.contains("/other"), "{error}"),
                    _ => unreachable!("unexpected refusing case: {name}"),
                }
            }
        }
    }

    #[expect(clippy::disallowed_methods)]
    fn init_repo(path: &Path) {
        thegn_core::fsperm::restrict_dir_to_owner(path).unwrap();
        let git = |args: &[&str]| {
            let status = thegn_core::util::git_cmd(path)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap();
            assert!(
                status.success(),
                "git {args:?} failed in {}",
                path.display()
            );
        };
        git(&["-c", "commit.gpgsign=false", "init"]);
        git(&["config", "user.email", "queue-test@example.invalid"]);
        git(&["config", "user.name", "Queue Test"]);
        std::fs::write(path.join("tracked"), "fixture\n").unwrap();
        git(&["add", "tracked"]);
        git(&["-c", "commit.gpgsign=false", "commit", "-m", "fixture"]);
    }

    #[test]
    fn worktree_from_another_repository_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let repo_a = dir.path().join("a");
        let repo_b = dir.path().join("b");
        std::fs::create_dir(&repo_a).unwrap();
        std::fs::create_dir(&repo_b).unwrap();
        init_repo(&repo_a);
        init_repo(&repo_b);
        let root = integrate::main_checkout(&repo_a).unwrap();
        let wt = repo_b.canonicalize().unwrap();
        let wt_main = integrate::main_checkout(&wt).unwrap();
        assert!(
            bind_checkout(&root, &wt, true, Some(&wt_main), Some("feat"), "feat").is_err(),
            "a worktree from repo B cannot be stored under repo A's queue"
        );
    }

    #[test]
    fn equivalent_path_spellings_bind_to_the_same_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_repo(&repo);
        let root = integrate::main_checkout(&repo).unwrap();
        let wt = repo.canonicalize().unwrap();
        let wt_main = integrate::main_checkout(&wt).unwrap();
        let alias_dir = root.parent().unwrap().join("alias");
        std::fs::create_dir(&alias_dir).unwrap();
        let alternate_root = alias_dir.join("..").join(root.file_name().unwrap());
        assert_ne!(root, alternate_root, "fixture uses distinct path spellings");
        assert_eq!(
            alternate_root.canonicalize().unwrap(),
            wt_main.canonicalize().unwrap()
        );

        assert_eq!(
            bind_checkout(
                &alternate_root,
                &wt,
                false,
                Some(&wt_main),
                Some("feat"),
                "feat"
            )
            .unwrap()
            .as_deref(),
            Some(wt.as_path()),
            "equivalent repository path spellings must remain bound"
        );
    }
}

#[cfg(test)]
mod typed_branch_tests {
    use super::worktree_branch;
    use std::path::Path;
    use thegn_core::remote::GitLoc;

    #[test]
    fn worktree_branch_failure_is_an_error_not_unknown() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let result = worktree_branch(&GitLoc::Local(dir.path().to_path_buf()));
        assert!(
            matches!(&result, Err(error) if error.to_string().contains("could not read the branch")),
            "{result:?}"
        );
    }

    #[test]
    fn worktree_branch_reads_the_branch() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        git(dir.path(), &["init", "-q", "-b", "feat"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        );
        assert_eq!(
            worktree_branch(&GitLoc::Local(dir.path().to_path_buf())).unwrap(),
            Some("feat".into())
        );
    }

    #[allow(clippy::disallowed_methods, reason = "test fixture git")]
    fn git(path: &Path, args: &[&str]) {
        let status = thegn_core::util::git_cmd(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "git {args:?} failed in {}",
            path.display()
        );
    }
}

#[cfg(test)]
mod drain_json_tests {
    use super::{drain_json, drain_step_line};
    use crate::pr_driver::{PrOutcome, PrStep};

    #[test]
    fn drain_step_line_makes_forge_text_inert() {
        let step = PrStep {
            key: "/repo#7",
            number: 7,
            branch: "feat",
            status: "needs_human",
            detail: "identity mismatch: https://forge.example/pr/7\u{1b}]52;c;cHduZWQ=\u{7}\nfake line",
        };
        let line = drain_step_line(&step).expect("settled transitions are logged");
        assert!(
            line.starts_with("  #7 needs_human — identity mismatch"),
            "{line}"
        );
        assert!(!line.contains('\u{1b}'), "{line:?}");
        assert!(!line.contains('\u{7}'), "{line:?}");
        assert!(!line.contains('\n'), "{line:?}");

        let transient = PrStep {
            status: "agent_running",
            ..step
        };
        assert!(drain_step_line(&transient).is_none());
    }

    #[test]
    fn auto_merge_armed_is_additive_and_not_reported_as_merged() {
        let out = PrOutcome {
            auto_merge_armed: vec![42],
            ..PrOutcome::default()
        };
        let json = drain_json(&out);
        assert_eq!(json["merged"], serde_json::json!([]));
        assert_eq!(json["auto_merge_armed"], serde_json::json!([42]));
    }

    #[test]
    fn merge_requested_is_additive_in_drain_json() {
        let out = PrOutcome {
            merge_requested: vec![42],
            ..Default::default()
        };
        let json = drain_json(&out);
        assert_eq!(json["merge_requested"], serde_json::json!([42]));
        assert_eq!(json["merged"], serde_json::json!([]));
    }

    #[test]
    fn queued_and_unknown_are_distinct_from_requested_and_confirmed() {
        let out = PrOutcome {
            queued: vec![42],
            merge_unknown: vec![43],
            ..Default::default()
        };
        let json = drain_json(&out);
        assert_eq!(json["queued"], serde_json::json!([42]));
        assert_eq!(json["merge_unknown"], serde_json::json!([43]));
        assert_eq!(json["merge_requested"], serde_json::json!([]));
        assert_eq!(json["confirmed"], serde_json::json!([]));
        assert_eq!(json["merged"], serde_json::json!([]));
    }

    #[test]
    fn drain_json_projects_unsupported_headless_holds_as_a_typed_list() {
        let out = PrOutcome {
            unsupported_headless_platform: vec![8],
            ..Default::default()
        };
        let reply = drain_json(&out);
        assert_eq!(
            reply["unsupported_headless_platform"],
            serde_json::json!([8])
        );
    }
}

#[cfg(test)]
mod list_outcome_tests {
    use super::{ListedRow, listed_rows, outcome_suffix};
    use thegn_core::ci_log::CiLogCandidate;
    use thegn_core::db::Db;
    use thegn_core::pr_queue::{AgentHeadOutcome, PrAgentAdmission, PrAgentAdmit};
    use thegn_core::store::WorktreeAuxStore;

    fn watching_row(db: &Db, number: u64) -> thegn_core::db::PrQueueRow {
        db.enqueue_bound_pr(
            "/repo",
            number,
            Some("/repo/wt"),
            "feature",
            "main",
            "github",
            &format!("https://github.com/me/repo/pull/{number}"),
        )
        .unwrap();
        let row = db
            .list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.number == number)
            .unwrap();
        db.update_pr_status(&row.key, "watching", None, None, None)
            .unwrap();
        db.list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.number == number)
            .unwrap()
    }

    fn admitted(
        db: &Db,
        row: &thegn_core::db::PrQueueRow,
        expected_attempts: u32,
    ) -> thegn_core::pr_queue::PrAgentLease {
        match db
            .admit_pr_agent(&PrAgentAdmit {
                key: &row.key,
                expected_attempts,
                expected_checkout_gen: row.checkout_gen,
                max_attempts: 3,
                head: "head-a",
                blocker: "ci",
                detail: "dispatch",
                lease_until_ms: thegn_core::util::now_ms() + 60_000,
                owner_hint: Some("test"),
                ci_candidate: None::<&CiLogCandidate>,
            })
            .unwrap()
        {
            PrAgentAdmission::Admitted(lease) => lease,
            other => panic!("expected admission, got {other:?}"),
        }
    }

    #[test]
    fn outcome_suffix_names_the_label() {
        let db = Db::open_memory().unwrap();
        let row = watching_row(&db, 1);
        let lease = admitted(&db, &row, 0);
        assert!(
            db.record_pr_agent_outcome(&lease, AgentHeadOutcome::LocalOnly)
                .unwrap()
        );
        let record = db.pr_agent_outcome(&row.key).unwrap().unwrap();

        assert_eq!(
            outcome_suffix(Some(&record)),
            "  [last agent run: committed locally, nothing pushed]"
        );
    }

    #[test]
    fn outcome_suffix_is_empty_without_a_record() {
        assert_eq!(outcome_suffix(None), "");
    }

    #[test]
    fn listed_rows_attach_the_recorded_outcome_of_the_latest_generation() {
        let db = Db::open_memory().unwrap();
        let first = watching_row(&db, 1);
        let second = watching_row(&db, 2);
        let lease = admitted(&db, &first, 0);
        assert!(
            db.record_pr_agent_outcome(&lease, AgentHeadOutcome::LocalOnly)
                .unwrap()
        );

        let rows = [first.clone(), second];
        let listed = listed_rows(&db, &rows).unwrap();
        let first_listed = listed.iter().find(|entry| entry.row.number == 1).unwrap();
        assert_eq!(
            first_listed
                .agent_outcome
                .as_ref()
                .map(|record| record.outcome),
            Some("local_only")
        );
        let second_listed = listed.iter().find(|entry| entry.row.number == 2).unwrap();
        assert!(second_listed.agent_outcome.is_none());

        assert!(
            db.release_pr_agent(&lease, Some(("queued", "again")))
                .unwrap()
        );
        db.update_pr_status(&first.key, "watching", None, None, None)
            .unwrap();
        let next_lease = admitted(&db, &first, 1);
        let latest = listed_rows(&db, &rows).unwrap();
        let first_latest = latest.iter().find(|entry| entry.row.number == 1).unwrap();
        assert!(first_latest.agent_outcome.is_none());
        assert!(
            db.release_pr_agent(&next_lease, Some(("queued", "finished")))
                .unwrap()
        );
    }

    #[test]
    fn listed_row_json_flattens_the_row_and_adds_agent_outcome() {
        let db = Db::open_memory().unwrap();
        let row = watching_row(&db, 1);
        let lease = admitted(&db, &row, 0);
        assert!(
            db.record_pr_agent_outcome(&lease, AgentHeadOutcome::LocalOnly)
                .unwrap()
        );
        let listed = listed_rows(&db, std::slice::from_ref(&row)).unwrap();
        let value = serde_json::to_value(&listed[0]).unwrap();

        assert_eq!(value["number"], 1);
        assert_eq!(value["agent_outcome"]["outcome"], "local_only");
        assert_eq!(
            value["agent_outcome"]["label"],
            "committed locally, nothing pushed"
        );
        assert!(value["agent_outcome"]["recorded_at"].as_i64().unwrap() > 0);
    }

    #[test]
    fn listed_row_json_exposes_the_typed_refusal() {
        let db = Db::open_memory().unwrap();
        let row = watching_row(&db, 1);
        // The refusal records itself against the row's head and mirrors itself
        // into `detail`; the JSON carries the type, not just the wording.
        assert!(
            db.record_pr_agent_refusal(
                &row.key,
                None,
                None,
                &thegn_core::pr_queue::AgentAdmissionRefusal::PromptInvalid {
                    kind: thegn_core::agent_task::TaskKind::PrCiFailure,
                },
            )
            .unwrap()
        );
        let stored = db
            .list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.number == 1)
            .unwrap();
        let listed = listed_rows(&db, std::slice::from_ref(&stored)).unwrap();
        let value = serde_json::to_value(&listed[0]).unwrap();

        assert_eq!(
            value["admission_refusal"]["PromptInvalid"]["kind"], "pr_ci_failure",
            "the durable encoding keeps the task kind's wire id"
        );
        assert!(
            value["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("template")),
            "detail={:?}",
            value["detail"]
        );
        assert!(
            value.get("admission_refusal_head").is_none(),
            "the head is internal bookkeeping, not part of the JSON surface"
        );
    }

    #[test]
    fn listed_row_json_has_a_null_agent_outcome_when_none_is_recorded() {
        let db = Db::open_memory().unwrap();
        let row = watching_row(&db, 1);
        let listed: Vec<ListedRow<'_>> = listed_rows(&db, std::slice::from_ref(&row)).unwrap();
        let value = serde_json::to_value(&listed[0]).unwrap();

        assert!(value["agent_outcome"].is_null());
        assert!(value["status"].is_string());
    }
}
