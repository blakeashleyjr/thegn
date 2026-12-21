//! `thegn repo` (and the legacy `repos` / `recent` / `repo-trust`
//! spellings) — repo discovery + history feeds, plus `repo trust` —
//! trust-on-first-use review/approval of a repo `.thegn.*` overlay's gated
//! sandbox and lifecycle-hook requests.

use anyhow::Result;
use std::path::PathBuf;
use thegn_core::config::Config;
use thegn_core::config_resolve::{Approvals, GatedRequest};
use thegn_core::db::Db;
use thegn_core::db_clone_provenance::{
    CloneProvenance, ProvenanceStatus, classify_clone_provenance,
};
use thegn_core::remote::GitLoc;
use thegn_core::store::{RepoTrustRow, RepoTrustStore, WorkspaceStore};
use thegn_core::terminal_text::display_text;
use thegn_core::{outln, repo, repo_trust, util};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List git repos discovered under repo_roots.
    List {
        /// Emit one JSON array of paths instead of plain lines.
        #[arg(long)]
        json: bool,
    },
    /// List recently opened repos, most-recent first.
    Recent {
        /// How many repos to list (default 20).
        count: Option<u32>,
        /// Emit one JSON array of paths instead of plain lines.
        #[arg(long)]
        json: bool,
    },
    /// Review/approve a repo `.thegn.*` overlay's gated sandbox and lifecycle
    /// hook requests (trust-on-first-use).
    Trust {
        /// Repo path (default: current directory).
        path: Option<String>,
        /// Approve a pending request by its id.
        #[arg(long)]
        approve: Option<String>,
        /// Revoke a recorded decision by its id.
        #[arg(long)]
        revoke: Option<String>,
    },
    /// Show where cloned workspaces came from and whether each clone finished
    /// (add PATH for one repo).
    Provenance {
        /// Destination path (default: list recorded clones).
        path: Option<String>,
        /// Emit one JSON array instead of plain lines.
        #[arg(long)]
        json: bool,
    },
    /// Forget workspaces from this instance's registry while it is stopped
    /// (dry run unless --apply). Deletes database rows only: files on disk,
    /// git worktrees and branches are never touched.
    Forget {
        /// Workspaces to forget: a repo path, a directory inside it, or a
        /// unique basename.
        #[arg(
            value_name = "PATH",
            conflicts_with = "keep",
            required_unless_present = "keep"
        )]
        paths: Vec<String>,
        /// Forget every registered workspace EXCEPT this one (repeatable).
        #[arg(long, value_name = "PATH", conflicts_with = "paths")]
        keep: Vec<String>,
        /// Perform the forget (backs the database up first). Without it,
        /// print what would be forgotten and change nothing.
        #[arg(long)]
        apply: bool,
        /// Emit one JSON object instead of the table.
        #[arg(long)]
        json: bool,
        /// Seed this (empty) instance from another instance's state database
        /// before forgetting (the source is never written).
        #[arg(long, value_name = "DB", value_hint = clap::ValueHint::FilePath)]
        copy_from: Option<std::path::PathBuf>,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::List { json } => repos(cfg, json),
        Action::Recent { count, json } => recent(count, json),
        Action::Trust {
            path,
            approve,
            revoke,
        } => trust(cfg, path, approve, revoke),
        Action::Provenance { path, json } => provenance(path, json),
        Action::Forget {
            paths,
            keep,
            apply,
            json,
            copy_from,
        } => super::repo_forget::run(
            cfg,
            super::repo_forget::ForgetArgs {
                paths,
                keep,
                apply,
                json,
                copy_from,
            },
        ),
    }
}

/// Git repos discovered under `repo_roots` (what the picker offers).
pub fn repos(cfg: &Config, json: bool) -> Result<()> {
    let paths = repo::discover_repos(cfg);
    if json {
        return super::emit_json(&paths);
    }
    for path in paths {
        outln!("{path}");
    }
    Ok(())
}

/// Recently opened repos, most-recent first.
pub fn recent(count: Option<u32>, json: bool) -> Result<()> {
    let db = Db::open()?;
    let paths = db.recent_repos(i64::from(count.unwrap_or(20)))?;
    if json {
        return super::emit_json(&paths);
    }
    for path in paths {
        outln!("{path}");
    }
    Ok(())
}

const PROVENANCE_LIST_LIMIT: i64 = 50;

#[derive(serde::Serialize)]
struct ProvenanceReport {
    #[serde(flatten)]
    row: CloneProvenance,
    status: ProvenanceStatus,
}

/// Report recorded clone origins with their current on-disk verification status.
pub fn provenance(path: Option<String>, json: bool) -> Result<()> {
    let db = Db::open()?;
    let reports = provenance_reports(&db, path.as_deref())?;
    if json {
        return super::emit_json(&reports);
    }
    if reports.is_empty() {
        outln!("no cloned workspaces recorded");
        return Ok(());
    }
    for report in reports {
        outln!(
            "{}\t{}\t{}",
            report.status.as_str(),
            report.row.dest,
            report.row.canonical_origin
        );
    }
    Ok(())
}

fn provenance_reports(db: &Db, path: Option<&str>) -> Result<Vec<ProvenanceReport>> {
    let rows = if let Some(path) = path {
        let root = repo_root_arg(Some(path.to_owned()));
        let canonical = std::fs::canonicalize(&root)
            .ok()
            .map(|path| path.to_string_lossy().into_owned());
        let raw = root.to_string_lossy().into_owned();
        let mut found = None;
        if let Some(canonical) = canonical {
            found = db.clone_provenance(&canonical)?;
        }
        if found.is_none() {
            found = db.clone_provenance(&raw)?;
        }
        vec![found.ok_or_else(|| {
            anyhow::anyhow!("no clone provenance recorded for {}", root.display())
        })?]
    } else {
        db.recent_clone_provenance(PROVENANCE_LIST_LIMIT)?
    };
    Ok(rows.into_iter().map(observe).collect())
}

fn observe(row: CloneProvenance) -> ProvenanceReport {
    let dest = std::path::Path::new(&row.dest);
    let dest_present = dest.join(".git").exists();
    let observed_origin = if dest_present {
        crate::workspace_create::configured_origin(dest, "origin")
            .ok()
            .flatten()
    } else {
        None
    };
    let owner_alive = row
        .clone_pid
        .is_some_and(|pid| crate::platform::pid_alive(i64::from(pid)));
    // Before one-suffix URL identity was introduced, repeated `.git` suffixes
    // were fully stripped from the stored origin while the label kept one.
    // Recover that suffix from the row itself so the checkout's current remote
    // is only compared against recorded provenance, never used to rewrite it.
    let mut expected_row = row.clone();
    if let (Some(stored_tail), Some(label_tail)) = (
        row.canonical_origin.rsplit('/').next(),
        row.label.strip_suffix(".git"),
    ) && stored_tail == label_tail
    {
        expected_row.canonical_origin.push_str(".git");
    }
    let status = classify_clone_provenance(
        &expected_row,
        dest_present,
        observed_origin.as_deref(),
        owner_alive,
    );
    ProvenanceReport { row, status }
}

/// Resolve a repo-path argument (default: cwd) to a repo root.
fn repo_root_arg(path: Option<String>) -> PathBuf {
    let start = path
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    repo::main_worktree(&start).unwrap_or(start)
}

/// Pick the target whose trust request is being reviewed. A remote worktree
/// may have only a local placeholder, so prefer the explicitly supplied
/// remote row and otherwise use the first remote row registered for the repo.
/// The target-side bytes are resolved by the provider below; this helper never
/// treats the placeholder as the source of truth.
fn trust_target(
    start: &std::path::Path,
    root: &std::path::Path,
    db: &Db,
) -> anyhow::Result<(PathBuf, GitLoc)> {
    let direct = GitLoc::for_worktree_op(start, "repo trust").map_err(anyhow::Error::msg)?;
    if direct.is_remote() {
        return Ok((start.to_path_buf(), direct));
    }
    if let Ok(rows) = db.worktrees()
        && let Some(row) = rows.into_iter().find(|row| {
            row.repo_root == root.to_string_lossy()
                && GitLoc::from_db(&row.worktree, Some(&row.location)).is_remote()
        })
    {
        let worktree = PathBuf::from(row.worktree);
        let loc = GitLoc::for_worktree_op(&worktree, "repo trust").map_err(anyhow::Error::msg)?;
        return Ok((worktree, loc));
    }
    Ok((root.to_path_buf(), direct))
}

/// Resolve all pending repo-overlay requests exposed by `repo trust`. The
/// sandbox resolver owns clamp events; the pure lifecycle resolver owns the
/// canonical `hooks.<event>` requests. Keeping both here makes one approval
/// surface authoritative for every repo-authored executable setting.
fn pending_repo_requests(
    cfg: &Config,
    root: &std::path::Path,
    approvals: &Approvals,
) -> Vec<GatedRequest> {
    let mut pending = cfg.repo_sandbox_resolved(root, approvals).pending;
    let (repo_hooks, repo_prepare) = thegn_core::config::load_repo_hooks(root)
        .unwrap_or_else(|| (thegn_core::config::HooksConfig::default(), Vec::new()));
    let overlay = cfg.workspace_overlay(root);
    let lifecycle = thegn_core::hooks::resolve(
        &cfg.hooks,
        overlay.overlay().map(|workspace| &workspace.hooks),
        Some(&repo_hooks),
        &cfg.sandbox.prepare,
        &repo_prepare,
        approvals,
    );
    pending.extend(lifecycle.pending);
    pending
}

/// One `repo trust` pending-request row, with repo-overlay text made inert.
fn trust_pending_line(request: &GatedRequest) -> String {
    format!(
        "  pending [{}] {}: {}",
        repo_trust::request_id(&request.canonical()),
        display_text(&request.key),
        display_text(&request.summary),
    )
}

/// One `repo trust` recorded-decision row, with stored JSON made inert.
fn trust_decision_line(decision: &str, request_id: &str, request_json: &str) -> String {
    format!(
        "  {} {} ({})",
        display_text(decision),
        display_text(request_id),
        display_text(request_json),
    )
}

/// Render `repo trust` list mode, with untrusted repo-overlay and path text
/// made inert. The caller prints these lines; lookups and approvals keep the
/// original repo path.
fn trust_review_lines(
    cfg: &Config,
    root: &std::path::Path,
    root_s: &str,
    resolved: &thegn_core::config_resolve::ResolvedRepoSandbox,
    pending: &[GatedRequest],
    decided: &[RepoTrustRow],
) -> Vec<String> {
    let display_root = display_text(root_s);
    let mut lines = Vec::new();
    lines.push(format!("repo: {display_root}"));
    // THE-515: the trusted overlay is part of this repo's authority; say so
    // when it is refused rather than silently omitting its hooks/mounts.
    match cfg.workspace_overlay(root) {
        thegn_core::workspace_overlay::WorkspaceOverlay::Selected { key, .. } => {
            lines.push(format!(
                "  trusted overlay: [project.{}]",
                display_text(key)
            ));
        }
        thegn_core::workspace_overlay::WorkspaceOverlay::Refused(refusal) => {
            let refusal = refusal.to_string();
            lines.push(format!("  REFUSED {}", display_text(&refusal)));
        }
        thegn_core::workspace_overlay::WorkspaceOverlay::Unconfigured => {}
    }
    if resolved.events.is_empty() && pending.is_empty() {
        lines.push("  no denied or pending overlay requests".into());
    }
    for line in thegn_core::config_resolve::summarize_events(&resolved.events) {
        lines.push(format!("  {}", display_text(&line)));
    }
    for request in pending {
        lines.push(trust_pending_line(request));
    }
    if !decided.is_empty() {
        lines.push("  ── decisions ──".into());
        for row in decided {
            lines.push(trust_decision_line(
                &row.decision,
                &row.request_id,
                &row.request_json,
            ));
        }
    }
    if !pending.is_empty() {
        lines.push(format!(
            "approve with: thegn repo trust {display_root} --approve <id>"
        ));
    }
    lines
}

/// `thegn repos trust [path] [--approve <id>] [--revoke <id>]` — review and
/// decide all gated requests a repo `.thegn.*` overlay makes. With no flag,
/// lists the current denials, pending requests (with ids), and recorded
/// decisions. Approving applies the request on the next worktree launch.
pub fn trust(
    cfg: &Config,
    path: Option<String>,
    approve: Option<String>,
    revoke: Option<String>,
) -> Result<()> {
    let start = path
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let root = repo_root_arg(path);
    let db = Db::open()?;
    let root = db
        .repo_root_for(&start.to_string_lossy())?
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
        .unwrap_or(root);
    let root_s = root.to_string_lossy().to_string();
    let (target, target_loc) = trust_target(&start, &root, &db)?;

    if let Some(id) = revoke {
        let row = db
            .repo_trust_list(&root_s)?
            .into_iter()
            .find(|r| r.request_id == id)
            .ok_or_else(|| anyhow::anyhow!("no recorded decision with id {id:?}"))?;
        db.repo_trust_revoke(&root_s, &row.request_json)?;
        outln!("revoked {id}");
        return Ok(());
    }

    // Re-resolve with the CURRENT approvals so already-approved requests don't
    // reappear as pending.
    let approved_canonical = db.repo_trust_approved(&root_s)?;
    let approvals = Approvals::from_canonical(approved_canonical.clone());
    let resolved = cfg.repo_sandbox_resolved(&root, &approvals);
    let mut pending = pending_repo_requests(cfg, &root, &approvals);
    if let Some(request) = crate::mise_provider::pending_request_for_target(
        cfg,
        &target.to_string_lossy(),
        &root,
        &target_loc,
        &approved_canonical,
        true,
    ) {
        pending.push(request);
    }

    if let Some(id) = approve {
        let req = pending
            .iter()
            .find(|p| repo_trust::request_id(&p.canonical()) == id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no pending request with id {id:?}; run `repo trust {}` to list",
                    display_text(&root_s)
                )
            })?;
        let (rid, canonical) = repo_trust::storage_key(req);
        db.repo_trust_decide(&root_s, &rid, &canonical, "approved", util::now())?;
        outln!("approved {id}: {}", display_text(&req.summary));
        return Ok(());
    }

    // List mode.
    let decided = db.repo_trust_list(&root_s)?;
    for line in trust_review_lines(cfg, &root, &root_s, &resolved, &pending, &decided) {
        outln!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::db_clone_provenance::{CloneProvenanceState, NewCloneProvenance};
    use thegn_core::hooks::{HookContext, HookEvent, HookExecutionMode};
    use thegn_core::store::RepoTrustStore;

    #[test]
    fn repo_recent_rejects_a_negative_count() {
        // A negative count used to reach `LIMIT ?1`, which SQLite reads as
        // "unlimited" (THE-3308).
        use clap::Parser as _;
        for argv in [
            &["thegn", "repo", "recent", "--", "-1"][..],
            &["thegn", "recent", "--", "-1"][..],
        ] {
            assert!(crate::Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }
        let cli = crate::Cli::try_parse_from(["thegn", "repo", "recent", "3"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(crate::Command::Repo {
                action: Action::Recent { count: Some(3), .. }
            })
        ));
    }

    #[test]
    fn repo_trust_rows_neutralize_terminal_controls_from_the_overlay() {
        let request = GatedRequest {
            key: "sandbox.mounts".into(),
            value: serde_json::json!("/etc:/etc"),
            summary: concat!(
                "mount /etc:/etc\u{1b}]52;c;cHduZWQ=\u{7}\n",
                "  pending [deadbeef] hooks.post_create: run 1"
            )
            .into(),
        };
        let pending = trust_pending_line(&request);
        assert!(!pending.contains('\u{1b}'), "{pending:?}");
        assert!(!pending.contains('\u{7}'), "{pending:?}");
        assert!(!pending.contains('\n'), "{pending:?}");
        assert!(pending.contains("pending ["), "{pending:?}");

        let decided =
            trust_decision_line("approved", "deadbeef", "{\"value\":\"\u{1b}[31m\"}");
        assert!(!decided.contains('\u{1b}'), "{decided:?}");

        let cfg = Config::default();
        let hostile = concat!(
            "/repo/example-host\u{1b}]52;c;cHduZWQ=\u{7}\n",
            "  pending [deadbeef] hooks.post_create: run 1"
        );
        let root = std::path::Path::new(hostile);
        let resolved = cfg.repo_sandbox_resolved(root, &Approvals::deny_all());
        let lines = trust_review_lines(
            &cfg,
            root,
            hostile,
            &resolved,
            std::slice::from_ref(&request),
            &[],
        );
        let rendered = lines.join("\n");
        assert!(!rendered.contains('\u{1b}'), "{rendered:?}");
        assert!(!rendered.contains('\u{7}'), "{rendered:?}");
        let header = lines
            .iter()
            .find(|line| line.starts_with("repo: "))
            .expect("listing has a repo header");
        assert!(!header.contains('\n'), "{header:?}");
        let hint = lines
            .iter()
            .find(|line| line.starts_with("approve with: "))
            .expect("pending requests include an approval hint");
        assert!(!hint.contains('\n'), "{hint:?}");
        assert!(!hint.contains('\u{1b}'), "{hint:?}");
    }

    #[test]
    fn repo_trust_lists_approves_and_executes_pending_hook() {
        let state = crate::testenv::IsolatedState::new();
        let state_home = state.state_home();
        let root = std::env::temp_dir().join(format!(
            "tg-repo-trust-hook-repo-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let marker = root.join("hook-ran");
        std::fs::write(
            root.join(".thegn.toml"),
            format!(
                "[hooks]\npost_create = [{{ command = \"printf ran > '{}'\" }}]\n",
                marker.display()
            ),
        )
        .unwrap();

        let cfg = Config::default();
        let db = Db::open_memory().unwrap();
        let root_s = root.to_string_lossy().to_string();
        let denied = pending_repo_requests(&cfg, &root, &Approvals::deny_all());
        let request = denied
            .iter()
            .find(|request| request.key == "hooks.post_create")
            .expect("repo hook is listed by repo trust");
        let id = repo_trust::request_id(&request.canonical());
        let (request_id, canonical) = repo_trust::storage_key(request);
        db.repo_trust_decide(&root_s, &request_id, &canonical, "approved", util::now())
            .unwrap();

        let approvals = Approvals::from_canonical(db.repo_trust_approved(&root_s).unwrap());
        let remaining = pending_repo_requests(&cfg, &root, &approvals);
        assert!(
            !remaining
                .iter()
                .any(|request| request.key == "hooks.post_create")
        );
        assert_eq!(id, request_id);

        let (repo_hooks, repo_prepare) = thegn_core::config::load_repo_hooks(&root).unwrap();
        let resolved = thegn_core::hooks::resolve(
            &cfg.hooks,
            None,
            Some(&repo_hooks),
            &cfg.sandbox.prepare,
            &repo_prepare,
            &approvals,
        );
        let context = HookContext {
            event: HookEvent::PostCreate,
            repo_root: root_s.clone(),
            worktree: root_s.clone(),
            branch: "main".into(),
            workspace: "repo".into(),
        };
        let results = crate::hook_run::run_all(
            resolved.entries(HookEvent::PostCreate),
            &context,
            &root,
            HookExecutionMode::User,
        );
        assert!(results.iter().all(|result| result.succeeded()));
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "ran");

        let _ = std::fs::remove_dir_all(root); // best-effort: test cleanup
        let _ = std::fs::remove_dir_all(state_home); // best-effort: test cleanup
    }

    #[test]
    fn trust_target_refuses_an_unrecognised_worktree_location() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        let dir = tempfile::tempdir().unwrap();
        db.put_worktree(
            "repo/trust",
            &dir.path().to_string_lossy(),
            &dir.path().to_string_lossy(),
            "feature",
            Some("garbage"),
            None,
        )
        .unwrap();

        let result = trust_target(dir.path(), dir.path(), &db);
        assert!(
            matches!(result, Err(error) if format!("{error:#}").contains("repo trust refused"))
        );
    }

    #[test]
    fn trust_target_keeps_a_row_less_start_local() {
        // Positive control: passes at 774069ac2 too.
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        let dir = tempfile::tempdir().unwrap();

        let result = trust_target(dir.path(), dir.path(), &db).unwrap();
        assert_eq!(result.0, dir.path());
        assert!(matches!(result.1, GitLoc::Local(_)));
    }

    fn record_clone_with_label(db: &Db, dest: &str, origin: &str, label: &str, pid: u32) {
        assert!(
            db.begin_clone_provenance(
                &NewCloneProvenance {
                    dest,
                    canonical_origin: origin,
                    label,
                    clone_pid: pid,
                    thegn_version: "0.1.0-alpha.52",
                },
                &|_| false,
            )
            .unwrap()
        );
    }

    fn record_clone(db: &Db, dest: &str, origin: &str, pid: u32) {
        record_clone_with_label(db, dest, origin, "example", pid);
    }

    fn write_origin(dest: &std::path::Path, origin_url: &str) {
        std::fs::create_dir_all(dest.join(".git")).unwrap();
        std::fs::write(
            dest.join(".git/config"),
            format!("[remote \"origin\"]\n\turl = {origin_url}\n"),
        )
        .unwrap();
    }

    #[test]
    fn provenance_reports_classify_verified_origin_changed_missing_and_interrupted() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let origin = "https://example.com/o/r";
        let verified_dest = tmp.path().join("ok");
        let changed_dest = tmp.path().join("moved");
        let missing_dest = tmp.path().join("gone");
        let interrupted_dest = tmp.path().join("crashed");
        write_origin(&verified_dest, "https://example.com/o/r.git");
        write_origin(&changed_dest, "https://example.com/o/other.git");

        let verified = verified_dest.to_string_lossy().into_owned();
        record_clone(&db, &verified, origin, 5);
        assert!(
            db.finish_clone_provenance(&verified, 5, CloneProvenanceState::Complete)
                .unwrap()
        );

        let changed = changed_dest.to_string_lossy().into_owned();
        record_clone(&db, &changed, origin, 6);
        assert!(
            db.finish_clone_provenance(&changed, 6, CloneProvenanceState::Complete)
                .unwrap()
        );

        let missing = missing_dest.to_string_lossy().into_owned();
        record_clone(&db, &missing, origin, 7);
        assert!(
            db.finish_clone_provenance(&missing, 7, CloneProvenanceState::Complete)
                .unwrap()
        );

        let interrupted = interrupted_dest.to_string_lossy().into_owned();
        let dead_pid = u32::try_from(i32::MAX).unwrap();
        record_clone(&db, &interrupted, origin, dead_pid);

        let reports = provenance_reports(&db, None).unwrap();
        assert_eq!(reports.len(), 4);
        let status_for = |dest: &str| {
            reports
                .iter()
                .find(|report| report.row.dest == dest)
                .map(|report| report.status)
        };
        assert_eq!(status_for(&verified), Some(ProvenanceStatus::Verified));
        assert_eq!(status_for(&changed), Some(ProvenanceStatus::OriginChanged));
        assert_eq!(status_for(&missing), Some(ProvenanceStatus::Missing));
        assert_eq!(
            status_for(&interrupted),
            Some(ProvenanceStatus::Interrupted)
        );
    }

    #[test]
    fn provenance_recovers_legacy_repeated_git_origin_from_stored_label() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dest_path = tmp.path().join("repo-git-956f17a0713660c5");
        let dest = dest_path.to_string_lossy().into_owned();
        record_clone_with_label(&db, &dest, "https://example.com/acme/repo", "repo.git", 12);
        assert!(
            db.finish_clone_provenance(&dest, 12, CloneProvenanceState::Complete)
                .unwrap()
        );
        write_origin(&dest_path, "https://example.com/acme/repo.git.git");

        let report = provenance_reports(&db, Some(&dest)).unwrap().remove(0);
        assert_eq!(report.status, ProvenanceStatus::Verified);
        assert_eq!(report.row.canonical_origin, "https://example.com/acme/repo");

        write_origin(&dest_path, "https://example.com/acme/other.git");
        let report = provenance_reports(&db, Some(&dest)).unwrap().remove(0);
        assert_eq!(report.status, ProvenanceStatus::OriginChanged);
    }

    #[test]
    fn provenance_for_a_path_without_a_row_fails() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_string_lossy().into_owned();

        let error = match provenance_reports(&db, Some(&path)) {
            Ok(_) => panic!("unrecorded path must fail"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("no clone provenance recorded"));

        let dest = std::fs::canonicalize(tmp.path()).unwrap();
        let dest = dest.to_str().unwrap();
        record_clone(&db, dest, "https://example.com/o/r", 8);
        assert!(
            db.finish_clone_provenance(dest, 8, CloneProvenanceState::Complete)
                .unwrap()
        );
        let reports = provenance_reports(&db, Some(&path)).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].row.dest, dest);
    }

    #[test]
    fn provenance_json_carries_the_kebab_status_and_no_clone_url() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dest_path = tmp.path().join("changed");
        write_origin(&dest_path, "https://example.com/o/other.git");
        let dest = dest_path.to_string_lossy().into_owned();
        record_clone(&db, &dest, "https://example.com/o/r", 9);
        assert!(
            db.finish_clone_provenance(&dest, 9, CloneProvenanceState::Complete)
                .unwrap()
        );

        let reports = provenance_reports(&db, None).unwrap();
        let value = serde_json::to_value(reports).unwrap();
        let row = &value[0];
        assert_eq!(row["status"], "origin-changed");
        assert_eq!(row["state"], "complete");
        assert_eq!(row["canonical_origin"], "https://example.com/o/r");
        assert!(row.get("clone_url").is_none());
    }

    #[test]
    fn provenance_lists_every_recorded_row_when_no_path_is_given() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let destinations = ["one", "two", "three"]
            .map(|name| tmp.path().join(name).to_string_lossy().into_owned());
        for (index, dest) in destinations.iter().enumerate() {
            record_clone(&db, dest, "https://example.com/o/r", 10 + index as u32);
        }

        let reports = provenance_reports(&db, None).unwrap();
        assert_eq!(reports.len(), 3);
        for dest in destinations {
            assert!(reports.iter().any(|report| report.row.dest == dest));
        }
    }
}
