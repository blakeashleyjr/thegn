//! Database, cache, and bounded git facts for the Info screen.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};

use crate::config::Config;
use crate::forge::model::{PanelState, PrPanel};
use crate::info_model::{
    Field, GitFacts, InfoTarget, LiveFacts, SessionRow, Source, age, clean, keys, scrub_url,
};
use crate::models::{WorkspaceRow, WorktreeRow};
use crate::remote::GitLoc;
use crate::store::{CacheStore, NotificationStore, WorkspaceStore, WorktreeAuxStore, ZoneStore};

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn redacted_text(text: &str, max: usize) -> String {
    let line = crate::log_redact::redact_text_line(text);
    let scrubbed = line.split(' ').map(scrub_url).collect::<Vec<_>>().join(" ");
    clean(&scrubbed, max)
}

/// A state-database read that failed: never shown as unset or not measured,
/// which would claim a fact the read could not establish.
fn state_db_unknown(key: &str, label: &str, error: &anyhow::Error) -> Field {
    Field::unknown(key, label, format!("state db read failed: {error}")).warned()
}

fn contains_path(root: &Path, path: &Path) -> bool {
    if same_path(root, path) || path.starts_with(root) {
        return true;
    }
    // A recorded path under a symlinked parent (`/tmp` → `/private/tmp`,
    // `/home` → `/var/home`) never prefixes the canonical cwd textually.
    match (root.canonicalize(), path.canonicalize()) {
        (Ok(root), Ok(path)) => path.starts_with(root),
        _ => false,
    }
}

fn path_depth(path: &Path) -> usize {
    path.canonicalize().map_or_else(
        |_| path.components().count(),
        |path| path.components().count(),
    )
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn workspace_for<'a>(
    workspaces: &'a [WorkspaceRow],
    slugs: &[(String, String)],
    selector: &str,
) -> Option<&'a WorkspaceRow> {
    workspaces
        .iter()
        .find(|row| same_path(Path::new(&row.repo_path), Path::new(selector)))
        .or_else(|| {
            slugs.iter().find_map(|(repo, slug)| {
                (slug == selector)
                    .then(|| {
                        workspaces
                            .iter()
                            .find(|row| same_path(Path::new(&row.repo_path), Path::new(repo)))
                    })
                    .flatten()
            })
        })
        .or_else(|| workspaces.iter().find(|row| row.name == selector))
}

fn target_for_workspace(row: &WorkspaceRow) -> InfoTarget {
    InfoTarget {
        repo_root: row.repo_path.clone(),
        worktree: None,
    }
}

fn target_for_worktree(row: &WorktreeRow) -> InfoTarget {
    InfoTarget {
        repo_root: row.repo_root.clone(),
        worktree: Some(row.worktree.clone()),
    }
}

/// Resolve the explicit or implicit Info target without mutating the database.
pub fn resolve_target(
    db: &crate::db::Db,
    workspace: Option<&str>,
    worktree: Option<&str>,
    here: &Path,
) -> Result<InfoTarget> {
    let worktrees = db.worktrees()?;
    let workspaces = db.workspaces()?;
    let slugs = db.repo_slug_rows()?;
    let selected_workspace = workspace
        .map(|selector| {
            workspace_for(&workspaces, &slugs, selector)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no workspace with path, slug, or name {selector}"))
        })
        .transpose()?;
    let selected_worktree = if let Some(selector) = worktree {
        if let Some(row) = worktrees.iter().find(|row| {
            row.worktree == selector || same_path(Path::new(&row.worktree), Path::new(selector))
        }) {
            Some(row)
        } else {
            // `--workspace` narrows a branch name that several repos share.
            let matches: Vec<_> = worktrees
                .iter()
                .filter(|row| row.branch == selector)
                .filter(|row| {
                    selected_workspace.as_ref().is_none_or(|workspace| {
                        same_path(Path::new(&workspace.repo_path), Path::new(&row.repo_root))
                    })
                })
                .collect();
            match matches.as_slice() {
                [row] => Some(*row),
                [] => bail!("no worktree with path or branch {selector}"),
                rows => {
                    let repos = rows
                        .iter()
                        .map(|row| row.repo_root.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    bail!("branch {selector} matches several worktrees: {repos}");
                }
            }
        }
    } else {
        None
    };
    if let (Some(workspace), Some(worktree)) = (&selected_workspace, selected_worktree) {
        if !same_path(
            Path::new(&workspace.repo_path),
            Path::new(&worktree.repo_root),
        ) {
            bail!(
                "worktree {} does not belong to workspace {}",
                worktree.worktree,
                workspace.repo_path
            );
        }
        return Ok(target_for_worktree(worktree));
    }
    if let Some(worktree) = selected_worktree {
        return Ok(target_for_worktree(worktree));
    }
    if let Some(workspace) = selected_workspace {
        return Ok(target_for_workspace(&workspace));
    }
    if let Some(row) = worktrees
        .iter()
        .filter(|row| contains_path(Path::new(&row.worktree), here))
        .max_by_key(|row| {
            let root = Path::new(&row.worktree);
            (same_path(root, here), path_depth(root))
        })
    {
        return Ok(target_for_worktree(row));
    }
    if let Some(row) = workspaces
        .iter()
        .filter(|row| contains_path(Path::new(&row.repo_path), here))
        .max_by_key(|row| {
            let root = Path::new(&row.repo_path);
            (same_path(root, here), path_depth(root))
        })
    {
        return Ok(target_for_workspace(row));
    }
    if let Some(root) = crate::repo::main_worktree(here)
        && let Some(row) = workspaces
            .iter()
            .find(|row| same_path(Path::new(&row.repo_path), &root))
    {
        return Ok(target_for_workspace(row));
    }
    bail!("not inside a thegn workspace; pass --workspace <slug|path>")
}

/// Identity facts for the workspace root.
pub fn workspace_identity(cfg: &Config, db: &crate::db::Db, repo_root: &Path) -> Vec<Field> {
    let root = path_string(repo_root);
    let row = match db.workspaces() {
        Ok(rows) => rows
            .into_iter()
            .find(|row| same_path(Path::new(&row.repo_path), repo_root)),
        Err(error) => {
            return vec![Field::unknown(
                keys::WORKSPACE_NAME,
                "Name",
                error.to_string(),
            )];
        }
    };
    let Some(row) = row else {
        return vec![Field::unknown(
            keys::WORKSPACE_NAME,
            "Name",
            "workspace is not registered",
        )];
    };
    let mut fields = vec![
        Field::value(keys::WORKSPACE_NAME, "Name", row.name, Source::Database),
        match db.repo_slug_lookup(&row.repo_path) {
            Ok(Some(slug)) => Field::value(keys::WORKSPACE_SLUG, "Slug", slug, Source::Database),
            Ok(None) => Field::unset(keys::WORKSPACE_SLUG, "Slug", Source::Database),
            Err(error) => Field::unknown(
                keys::WORKSPACE_SLUG,
                "Slug",
                format!("state db read failed: {error}"),
            )
            .warned(),
        },
        Field::value(
            keys::WORKSPACE_REPO,
            "Repo",
            &row.repo_path,
            Source::Database,
        ),
        Field::value(keys::WORKSPACE_KIND, "Kind", row.kind, Source::Database),
    ];
    match crate::worktree::default_branch_checked(repo_root) {
        Ok(branch) => fields.push(Field::value(
            keys::WORKSPACE_DEFAULT_BRANCH,
            "Default branch",
            branch,
            Source::Git,
        )),
        Err(error) => fields.push(Field::unknown(
            keys::WORKSPACE_DEFAULT_BRANCH,
            "Default branch",
            error,
        )),
    }
    match GitLoc::Local(repo_root.to_path_buf()).origin_url() {
        Some(origin) => fields.push(Field::value(
            keys::WORKSPACE_ORIGIN,
            "Origin",
            redacted_text(&origin, 512),
            Source::Git,
        )),
        None => fields.push(Field::unset(keys::WORKSPACE_ORIGIN, "Origin", Source::Git)),
    }
    match cfg.workspace_overlay(repo_root) {
        crate::workspace_overlay::WorkspaceOverlay::Selected { key, .. } => {
            fields.push(Field::value(
                keys::WORKSPACE_BLOCK,
                "Block",
                format!("[workspace.{key}]"),
                Source::Workspace(key.to_string()),
            ))
        }
        crate::workspace_overlay::WorkspaceOverlay::Refused(reason) => {
            fields.push(Field::unknown(keys::WORKSPACE_BLOCK, "Block", reason.to_string()).warned())
        }
        crate::workspace_overlay::WorkspaceOverlay::Unconfigured => {
            fields.push(Field::unset(keys::WORKSPACE_BLOCK, "Block", Source::Global))
        }
    }
    let discovery = crate::config_repo::discover_repo_overlay(repo_root);
    match discovery.selected() {
        Some(candidate) => {
            let mut field = Field::value(
                keys::WORKSPACE_REPO_OVERLAY,
                "Repo overlay",
                candidate.path.display().to_string(),
                Source::Repo(candidate.path.display().to_string()),
            );
            if discovery.conflict_message().is_some() {
                field = field.warned();
            }
            fields.push(field);
        }
        None if discovery.is_ambiguous() => fields.push(
            Field::unknown(
                keys::WORKSPACE_REPO_OVERLAY,
                "Repo overlay",
                discovery
                    .conflict_message()
                    .unwrap_or_else(|| "ambiguous repo overlay".into()),
            )
            .warned(),
        ),
        None if let Some(candidate) = discovery.unreadable_candidates().first() => fields.push(
            Field::unknown(
                keys::WORKSPACE_REPO_OVERLAY,
                "Repo overlay",
                format!("{}: {}", candidate.path.display(), candidate.error),
            )
            .warned(),
        ),
        None => fields.push(Field::unset(
            keys::WORKSPACE_REPO_OVERLAY,
            "Repo overlay",
            Source::Repo(root),
        )),
    }
    fields
}

fn session_summary(sessions: &[SessionRow]) -> String {
    let mut counts = BTreeMap::<String, usize>::new();
    for session in sessions {
        *counts.entry(session.program.clone()).or_default() += 1;
    }
    let detail = counts
        .into_iter()
        .map(|(program, count)| format!("{program} {count}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{} open ({detail})", sessions.len())
}

/// Aggregate workspace-level database, cache, and sidebar facts.
pub fn workspace_stats(
    db: &crate::db::Db,
    repo_root: &Path,
    live: &LiveFacts,
    now: i64,
) -> Vec<Field> {
    let root = path_string(repo_root);
    let (workspace_rows, mut fields) = match db.worktrees() {
        Ok(rows) => {
            let workspace_rows: Vec<_> = rows
                .into_iter()
                .filter(|row| same_path(Path::new(&row.repo_root), repo_root))
                .collect();
            let count = workspace_rows.len();
            (
                workspace_rows,
                vec![Field::value(
                    keys::STATS_WORKTREES,
                    "Worktrees",
                    count.to_string(),
                    Source::Database,
                )],
            )
        }
        Err(error) => (
            Vec::new(),
            vec![Field::unknown(
                keys::STATS_WORKTREES,
                "Worktrees",
                error.to_string(),
            )],
        ),
    };
    match &live.sessions {
        Some(all) => {
            let paths = workspace_rows
                .iter()
                .map(|row| row.worktree.clone())
                .collect::<Vec<_>>();
            let sessions = sessions_for(all, repo_root, &paths, None);
            fields.push(Field::value(
                keys::STATS_SESSIONS,
                "Sessions",
                session_summary(&sessions),
                live.sessions_source.clone().unwrap_or(Source::Sidebar),
            ));
        }
        None => fields.push(Field::not_measured(keys::STATS_SESSIONS, "Sessions")),
    }
    match (db.all_worktree_disk(), db.all_worktree_disk_stamps()) {
        (Err(error), _) | (_, Err(error)) => {
            fields.push(Field::unknown(keys::STATS_DISK, "Disk", error.to_string()))
        }
        (Ok(disk), Ok(stamps)) => {
            let measured = workspace_rows
                .iter()
                .filter_map(|row| disk.get(&row.worktree).map(|(size, _)| (row, *size)))
                .collect::<Vec<_>>();
            if measured.is_empty() {
                fields.push(Field::not_measured(keys::STATS_DISK, "Disk"));
            } else {
                let total: i64 = measured.iter().map(|(_, size)| *size).sum();
                let oldest = workspace_rows
                    .iter()
                    .filter_map(|row| stamps.get(&row.worktree).copied())
                    .min();
                fields.push(Field::value(
                    keys::STATS_DISK,
                    "Disk",
                    format!(
                        "{} ({} of {} measured)",
                        crate::sandbox_manage::human_bytes(total.max(0) as u64),
                        measured.len(),
                        workspace_rows.len()
                    ),
                    Source::Cache {
                        name: "worktree_disk".into(),
                        at: oldest,
                    },
                ));
            }
        }
    }
    match live.workspace_ahead {
        Some((ahead, total)) => fields.push(Field::value(
            keys::STATS_AHEAD,
            "Ahead",
            format!("{ahead} of {total} worktrees ahead of base"),
            Source::Sidebar,
        )),
        None => fields.push(Field::not_measured(keys::STATS_AHEAD, "Ahead")),
    }
    match db.workspaces() {
        Ok(rows) => {
            if let Some(row) = rows
                .into_iter()
                .find(|row| same_path(Path::new(&row.repo_path), repo_root))
            {
                fields.push(Field::value(
                    keys::STATS_LAST_ACTIVE,
                    "Last active",
                    age(now, row.last_active),
                    Source::Database,
                ));
            } else {
                fields.push(Field::unknown(
                    keys::STATS_LAST_ACTIVE,
                    "Last active",
                    format!("workspace {root} is not registered"),
                ));
            }
        }
        Err(error) => fields.push(Field::unknown(
            keys::STATS_LAST_ACTIVE,
            "Last active",
            error.to_string(),
        )),
    }
    fields
}

fn parse_count(text: &str) -> std::result::Result<(u32, u32), String> {
    let mut parts = text.split_whitespace();
    let left = parts
        .next()
        .ok_or_else(|| "missing left count".to_string())?
        .parse::<u32>()
        .map_err(|e| e.to_string())?;
    let right = parts
        .next()
        .ok_or_else(|| "missing right count".to_string())?
        .parse::<u32>()
        .map_err(|e| e.to_string())?;
    Ok((left, right))
}

/// Locally measured git facts, one result per field: a failure measuring one
/// fact (e.g. `rev-list base...HEAD` when the base branch exists only as a
/// remote-tracking ref) must not hide the others that were measured.
struct MeasuredGit {
    dirty_files: std::result::Result<u32, String>,
    /// `(behind, ahead)` relative to the default branch.
    base_counts: std::result::Result<(u32, u32), String>,
    /// `Ok(None)` means no upstream is configured; read failures remain errors.
    upstream: std::result::Result<Option<String>, String>,
    /// `(behind, ahead)` relative to the upstream; `None` when there is no upstream.
    upstream_counts: Option<std::result::Result<(u32, u32), String>>,
}

fn git_facts(base: std::result::Result<&str, String>, wt: &Path) -> MeasuredGit {
    let loc = GitLoc::Local(wt.to_path_buf());
    let dirty_files = loc
        .git_text(&["status", "--porcelain"])
        .map(|text| text.lines().filter(|line| !line.is_empty()).count() as u32)
        .map_err(|e| e.to_string());
    let base_counts = base.and_then(|base| {
        loc.git_text(&[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...HEAD"),
        ])
        .map_err(|e| e.to_string())
        .and_then(|text| parse_count(&text))
    });
    let upstream =
        match loc.git_text(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]) {
            Ok(name) => Ok(Some(name)),
            Err(crate::git_run::GitTextError::Failed(crate::git_run::GitOutcome::Exit {
                code: Some(128),
                stderr_tail,
            })) if stderr_tail.contains("no upstream configured for branch") => Ok(None),
            Err(error) => Err(error.to_string()),
        };
    let upstream_counts = matches!(&upstream, Ok(Some(_))).then(|| {
        loc.git_text(&["rev-list", "--left-right", "--count", "@{u}...HEAD"])
            .map_err(|e| e.to_string())
            .and_then(|text| parse_count(&text))
    });
    MeasuredGit {
        dirty_files,
        base_counts,
        upstream,
        upstream_counts,
    }
}

fn add_measured_git_fields(fields: &mut Vec<Field>, measured: MeasuredGit) {
    fields.push(match measured.dirty_files {
        Ok(count) => Field::value(
            keys::WORKTREE_DIRTY,
            "Dirty",
            count.to_string(),
            Source::Git,
        ),
        Err(error) => Field::unknown(keys::WORKTREE_DIRTY, "Dirty", error),
    });
    fields.push(match measured.base_counts {
        Ok((_behind, ahead)) => Field::value(
            keys::WORKTREE_AHEAD_BASE,
            "Ahead base",
            ahead.to_string(),
            Source::Git,
        ),
        Err(error) => Field::unknown(keys::WORKTREE_AHEAD_BASE, "Ahead base", error),
    });
    fields.push(match &measured.upstream {
        Ok(Some(upstream)) => {
            Field::value(keys::WORKTREE_UPSTREAM, "Upstream", upstream, Source::Git)
        }
        Ok(None) => Field::unset(keys::WORKTREE_UPSTREAM, "Upstream", Source::Git),
        Err(error) => Field::unknown(keys::WORKTREE_UPSTREAM, "Upstream", error),
    });
    fields.push(match (&measured.upstream, measured.upstream_counts) {
        (Err(error), _) => Field::unknown(keys::WORKTREE_AHEAD_UPSTREAM, "Ahead upstream", error),
        (_, Some(Ok((_behind, ahead)))) => Field::value(
            keys::WORKTREE_AHEAD_UPSTREAM,
            "Ahead upstream",
            ahead.to_string(),
            Source::Git,
        ),
        (_, Some(Err(error))) => {
            Field::unknown(keys::WORKTREE_AHEAD_UPSTREAM, "Ahead upstream", error)
        }
        (Ok(None), None) => Field::not_measured(keys::WORKTREE_AHEAD_UPSTREAM, "Ahead upstream"),
        (Ok(Some(_)), None) => Field::not_measured(keys::WORKTREE_AHEAD_UPSTREAM, "Ahead upstream"),
    });
}

fn git_field(key: &str, label: &str, value: Option<u32>, source: Source) -> Field {
    match value {
        Some(value) => Field::value(key, label, value.to_string(), source),
        None => Field::not_measured(key, label),
    }
}

fn add_git_fields(fields: &mut Vec<Field>, facts: &GitFacts, source: Source) {
    fields.push(git_field(
        keys::WORKTREE_DIRTY,
        "Dirty",
        facts.dirty_files,
        source.clone(),
    ));
    fields.push(git_field(
        keys::WORKTREE_AHEAD_BASE,
        "Ahead base",
        facts.ahead_base,
        source.clone(),
    ));
    fields.push(match &facts.upstream {
        Some(upstream) => Field::value(
            keys::WORKTREE_UPSTREAM,
            "Upstream",
            upstream,
            source.clone(),
        ),
        None => Field::unset(keys::WORKTREE_UPSTREAM, "Upstream", source.clone()),
    });
    fields.push(git_field(
        keys::WORKTREE_AHEAD_UPSTREAM,
        "Ahead upstream",
        facts.ahead_upstream,
        source,
    ));
}

/// Per-worktree facts. Cache reads are always allowed; local git reads require `live.read_git`.
pub fn worktree_fields(
    db: &crate::db::Db,
    repo_root: &Path,
    worktree: &Path,
    live: &LiveFacts,
    now: i64,
) -> Vec<Field> {
    let wt = path_string(worktree);
    let row = match db.worktree_record(&wt) {
        Ok(Some(row)) => row,
        Ok(None) => {
            return vec![Field::unknown(
                keys::WORKTREE_PATH,
                "Path",
                "worktree is not registered",
            )];
        }
        Err(error) => {
            return vec![Field::unknown(
                keys::WORKTREE_PATH,
                "Path",
                error.to_string(),
            )];
        }
    };
    let mut fields = vec![
        Field::value(keys::WORKTREE_PATH, "Path", &row.worktree, Source::Database),
        Field::value(
            keys::WORKTREE_BRANCH,
            "Branch",
            &row.branch,
            Source::Database,
        ),
        Field::value(
            keys::WORKTREE_CREATED,
            "Created",
            age(now, row.created_at),
            Source::Database,
        ),
        if row.agent.trim().is_empty() {
            Field::unset(keys::WORKTREE_AGENT, "Agent", Source::Database)
        } else {
            Field::value(
                keys::WORKTREE_AGENT,
                "Last launched",
                row.agent,
                Source::Database,
            )
        },
        match row.observed_backend.as_deref() {
            Some(backend) if !backend.trim().is_empty() => Field::value(
                keys::WORKTREE_OBSERVED_BACKEND,
                "Observed backend",
                backend,
                Source::Recorded,
            ),
            _ => Field::unset(
                keys::WORKTREE_OBSERVED_BACKEND,
                "Observed backend",
                Source::Recorded,
            ),
        },
    ];
    fields.push(match GitLoc::from_db(&wt, Some(&row.location)) {
        GitLoc::Local(_) => Field::value(
            keys::WORKTREE_LOCATION,
            "Location",
            "local",
            Source::Database,
        ),
        GitLoc::Remote { ssh, path } => Field::value(
            keys::WORKTREE_LOCATION,
            "Location",
            clean(&format!("ssh {}:{path}", ssh.host), 120),
            Source::Database,
        ),
        GitLoc::Provider {
            control_prefix,
            path,
        } => Field::value(
            keys::WORKTREE_LOCATION,
            "Location",
            clean(
                &format!(
                    "provider: {} {path}",
                    crate::log_redact::redact_argv(&control_prefix).join(" ")
                ),
                120,
            ),
            Source::Database,
        ),
    });
    // Probed once: a failed probe is not memoized, so asking again for the
    // measured git facts would spawn git a second time.
    let base = crate::worktree::default_branch_checked(repo_root);
    match &base {
        Ok(base) => fields.push(Field::value(keys::WORKTREE_BASE, "Base", base, Source::Git)),
        Err(error) => fields.push(Field::unknown(keys::WORKTREE_BASE, "Base", error.clone())),
    }
    let local = matches!(GitLoc::from_db(&wt, Some(&row.location)), GitLoc::Local(_));
    if let Some(facts) = &live.git {
        add_git_fields(
            &mut fields,
            facts,
            live.git_source.clone().unwrap_or(Source::Git),
        );
    } else if live.read_git && local {
        add_measured_git_fields(
            &mut fields,
            git_facts(base.as_deref().map_err(Clone::clone), worktree),
        );
    } else {
        fields.extend([
            Field::not_measured(keys::WORKTREE_DIRTY, "Dirty"),
            Field::not_measured(keys::WORKTREE_AHEAD_BASE, "Ahead base"),
            Field::not_measured(keys::WORKTREE_UPSTREAM, "Upstream"),
            Field::not_measured(keys::WORKTREE_AHEAD_UPSTREAM, "Ahead upstream"),
        ]);
    }
    if let Ok(Some((json, _fetched_at))) = db.get_pr_cache(&GitLoc::worktree_cache_key(worktree)) {
        match serde_json::from_str::<PrPanel>(&json) {
            Ok(panel) if panel.branch == row.branch => {
                let field = match panel.state {
                    PanelState::Pr(status) => Field::value(
                        keys::WORKTREE_PR,
                        "PR",
                        format!(
                            "#{} {}{} {}",
                            status.number,
                            status.state,
                            if status.is_draft { " draft" } else { "" },
                            clean(&status.title, 60)
                        ),
                        Source::Cache {
                            name: "pr_cache".into(),
                            at: Some(panel.fetched_at),
                        },
                    ),
                    PanelState::NoPr => Field::value(
                        keys::WORKTREE_PR,
                        "PR",
                        "no open PR",
                        Source::Cache {
                            name: "pr_cache".into(),
                            at: Some(panel.fetched_at),
                        },
                    ),
                    other => Field::unknown(
                        keys::WORKTREE_PR,
                        "PR",
                        redacted_text(&format!("{other:?}"), 120),
                    ),
                };
                fields.push(field);
            }
            Ok(panel) => fields.push(Field::unknown(
                keys::WORKTREE_PR,
                "PR",
                format!("cached for branch {}", panel.branch),
            )),
            Err(error) => fields.push(Field::unknown(keys::WORKTREE_PR, "PR", error.to_string())),
        }
    } else {
        fields.push(Field::not_measured(keys::WORKTREE_PR, "PR"));
    }
    if let Ok(Some((json, fetched_at))) = db.get_ci_cache(&wt) {
        match crate::ci::decode_run_cache(&json)
            .and_then(|cache| cache.runs.into_iter().find(|run| run.branch == row.branch))
        {
            Some(run) => fields.push(Field::value(
                keys::WORKTREE_CI,
                "CI",
                format!(
                    "{} {}",
                    format!("{:?}", run.state).to_ascii_lowercase(),
                    run.name
                ),
                Source::Cache {
                    name: "ci_cache".into(),
                    at: Some(fetched_at),
                },
            )),
            None => fields.push(Field::not_measured(keys::WORKTREE_CI, "CI")),
        }
    } else {
        fields.push(Field::not_measured(keys::WORKTREE_CI, "CI"));
    }
    match db.linked_issues(&wt) {
        Ok(ids) => match ids.first().map(|first| (first.clone(), ids.len())) {
            Some((first, count)) => fields.push(Field::value(
                keys::WORKTREE_ISSUE,
                "Issue",
                if count > 1 {
                    format!("{first} (+{})", count - 1)
                } else {
                    first
                },
                Source::Database,
            )),
            None => fields.push(Field::unset(
                keys::WORKTREE_ISSUE,
                "Issue",
                Source::Database,
            )),
        },
        Err(error) => fields.push(
            Field::unknown(
                keys::WORKTREE_ISSUE,
                "Issue",
                format!("state db read failed: {error}"),
            )
            .warned(),
        ),
    }
    match db.list_dispatches() {
        Ok(dispatches) => {
            let active = dispatches
                .into_iter()
                .filter(|dispatch| dispatch.worktree_path == wt && dispatch.status.is_active())
                .map(|dispatch| {
                    format!(
                        "{} {} {} {}",
                        dispatch.issue_id,
                        dispatch.stage.unwrap_or_default(),
                        dispatch.agent_name,
                        dispatch.status.as_str()
                    )
                })
                .collect::<Vec<_>>();
            fields.push(if active.is_empty() {
                Field::unset(keys::WORKTREE_DISPATCH, "Dispatch", Source::Database)
            } else {
                Field::value(
                    keys::WORKTREE_DISPATCH,
                    "Dispatch",
                    active.join("; "),
                    Source::Database,
                )
            });
        }
        Err(error) => fields.push(state_db_unknown(
            keys::WORKTREE_DISPATCH,
            "Dispatch",
            &error,
        )),
    }
    fields.push(live.pipeline_stage.as_ref().map_or_else(
        || Field::not_measured(keys::WORKTREE_STAGE, "Stage"),
        |value| Field::value(keys::WORKTREE_STAGE, "Stage", value, Source::Sidebar),
    ));
    match db
        .list_merge_queue()
        .map(|rows| rows.into_iter().find(|queue| queue.worktree == wt))
    {
        Ok(Some(queue)) => {
            let has_error = queue.error_detail.is_some();
            let value = match queue.error_detail.as_deref() {
                Some(error) => format!(
                    "{} → {}: {}",
                    queue.status,
                    queue.target_branch,
                    redacted_text(error, 120)
                ),
                None => format!("{} → {}", queue.status, queue.target_branch),
            };
            let mut field = Field::value(
                keys::WORKTREE_MERGE_QUEUE,
                "Merge queue",
                value,
                Source::Database,
            );
            if has_error {
                field = field.warned();
            }
            fields.push(field);
        }
        Ok(None) => fields.push(Field::unset(
            keys::WORKTREE_MERGE_QUEUE,
            "Merge queue",
            Source::Database,
        )),
        Err(error) => fields.push(state_db_unknown(
            keys::WORKTREE_MERGE_QUEUE,
            "Merge queue",
            &error,
        )),
    }
    match db.get_worktree_disk(&wt) {
        Ok(Some((size, _, fetched_at))) => fields.push(Field::value(
            keys::WORKTREE_DISK,
            "Disk",
            crate::sandbox_manage::human_bytes(size.max(0) as u64),
            Source::Cache {
                name: "worktree_disk".into(),
                at: Some(fetched_at),
            },
        )),
        Ok(None) => fields.push(Field::not_measured(keys::WORKTREE_DISK, "Disk")),
        Err(error) => fields.push(
            Field::unknown(
                keys::WORKTREE_DISK,
                "Disk",
                format!("state db read failed: {error}"),
            )
            .warned(),
        ),
    }
    fields.push(live.activity.as_ref().map_or_else(
        || Field::not_measured(keys::WORKTREE_ACTIVITY, "Activity"),
        |value| Field::value(keys::WORKTREE_ACTIVITY, "Activity", value, Source::Sidebar),
    ));
    fields.push(live.devcontainer.as_ref().map_or_else(
        || Field::not_measured(keys::WORKTREE_DEVCONTAINER, "Devcontainer"),
        |value| {
            Field::value(
                keys::WORKTREE_DEVCONTAINER,
                "Devcontainer",
                value,
                Source::Sidebar,
            )
        },
    ));
    fields
}

/// Explicit database/config overrides that participate in resolving a target.
pub fn overrides(
    cfg: &Config,
    db: &crate::db::Db,
    repo_root: &Path,
    worktree: Option<&Path>,
) -> Vec<Field> {
    let mut fields = Vec::new();
    let wt = worktree.map(path_string);
    if let Some(path) = wt.as_deref() {
        match db.worktree_env(path) {
            Ok(Some(value)) => fields.push(Field::value(
                keys::OVERRIDE_WORKTREE_ENV,
                "Worktree env",
                value,
                Source::WorktreeDb,
            )),
            Ok(None) => {}
            Err(error) => fields.push(
                Field::unknown(
                    keys::OVERRIDE_WORKTREE_ENV,
                    "Worktree env",
                    format!("state db read failed: {error}"),
                )
                .warned(),
            ),
        }
    }
    if let Some(path) = wt.as_deref() {
        match db.worktree_sandbox_profile(path) {
            Ok(Some(value)) => fields.push(Field::value(
                keys::OVERRIDE_PROFILE_PIN,
                "Profile pin",
                value.as_str(),
                Source::WorktreeDb,
            )),
            Ok(None) => {}
            Err(error) => fields.push(
                Field::unknown(
                    keys::OVERRIDE_PROFILE_PIN,
                    "Profile pin",
                    format!("state db read failed: {error}"),
                )
                .warned(),
            ),
        }
    }
    if let Some(path) = wt.as_deref() {
        match db.worktree_sandbox(path) {
            Ok(Some(value))
                if {
                    let value = value.trim();
                    !value.is_empty() && value != "auto"
                } =>
            {
                fields.push(Field::value(
                    keys::OVERRIDE_BACKEND_PICK,
                    "Backend pick",
                    value,
                    Source::WorktreePick,
                ))
            }
            Ok(Some(_)) | Ok(None) => {}
            Err(error) => fields.push(
                Field::unknown(
                    keys::OVERRIDE_BACKEND_PICK,
                    "Backend pick",
                    format!("state db read failed: {error}"),
                )
                .warned(),
            ),
        }
    }
    match db.workspace_env(&path_string(repo_root)) {
        Ok(Some(value)) => fields.push(Field::value(
            keys::OVERRIDE_WORKSPACE_ENV,
            "Workspace env",
            value,
            Source::WorkspaceDb,
        )),
        Ok(None) => {}
        Err(error) => fields.push(
            Field::unknown(
                keys::OVERRIDE_WORKSPACE_ENV,
                "Workspace env",
                format!("state db read failed: {error}"),
            )
            .warned(),
        ),
    }
    if let crate::workspace_overlay::WorkspaceOverlay::Selected { key, overlay } =
        cfg.workspace_overlay(repo_root)
    {
        let default =
            serde_json::to_value(crate::config::WorkspaceConfig::default()).unwrap_or_default();
        let mut value = serde_json::to_value(overlay).unwrap_or_default();
        crate::redact::redact_json(&mut value);
        if let serde_json::Value::Object(map) = value {
            let mut names = map
                .iter()
                .filter(|(key, value)| {
                    key.as_str() != "repo_path" && default.get(key.as_str()) != Some(value)
                })
                .map(|(key, _)| key)
                .cloned()
                .collect::<Vec<_>>();
            names.sort();
            if !names.is_empty() {
                fields.push(Field::value(
                    keys::OVERRIDE_WORKSPACE_BLOCK,
                    "Workspace block",
                    names.join(", "),
                    Source::Workspace(key.to_string()),
                ));
            }
        }
    }
    if let Some(candidate) = crate::config_repo::discover_repo_overlay(repo_root).selected() {
        fields.push(Field::value(
            keys::OVERRIDE_REPO_OVERLAY,
            "Repo overlay",
            candidate.path.display().to_string(),
            Source::Repo(candidate.path.display().to_string()),
        ));
    }
    if let Some(path) = wt {
        match db.zone_of_worktree(&path) {
            Ok(Some(zone)) => fields.push(Field::value(
                keys::OVERRIDE_ZONE,
                "Zone",
                zone.name.clone(),
                Source::Zone(zone.name),
            )),
            Ok(None) => {}
            Err(error) => fields.push(state_db_unknown(keys::OVERRIDE_ZONE, "Zone", &error)),
        }
    }
    fields
}

/// Keep only sessions belonging to the selected worktree or workspace.
pub fn sessions_for(
    all: &[SessionRow],
    repo_root: &Path,
    worktrees: &[String],
    worktree: Option<&Path>,
) -> Vec<SessionRow> {
    all.iter()
        .filter(|session| match (worktree, session.worktree.as_deref()) {
            (Some(worktree), Some(path)) => path == worktree.to_string_lossy().as_ref(),
            (Some(_), None) => false,
            (None, Some(path)) => {
                worktrees.iter().any(|wt| wt == path) || Path::new(path).starts_with(repo_root)
            }
            (None, None) => false,
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let output = crate::util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=thegn-test",
                "-c",
                "user.email=thegn-test@example.invalid",
            ])
            .args(args)
            .output()
            .expect("git fixture command starts");
        assert!(
            output.status.success(),
            "git fixture command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn committed_repo(dir: &Path) {
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("fixture"), "first\n").expect("write fixture");
        git(dir, &["add", "fixture"]);
        git(dir, &["commit", "-q", "-m", "initial"]);
    }

    #[test]
    fn resolve_target_prefers_registered_path_and_unique_branch() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.put_worktree("repo/wt", "/repo", "/repo/wt", "feature", None, None)
            .unwrap();
        let by_path = resolve_target(&db, None, Some("/repo/wt"), Path::new("/tmp")).unwrap();
        assert_eq!(by_path.worktree.as_deref(), Some("/repo/wt"));
        let by_branch = resolve_target(&db, None, Some("feature"), Path::new("/tmp")).unwrap();
        assert_eq!(by_branch, by_path);
    }

    #[test]
    fn resolve_target_rejects_ambiguous_branch_and_mismatched_workspace() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.put_workspace("/other", "Other", "repo").unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "same", None, None)
            .unwrap();
        db.put_worktree("other/a", "/other", "/other/a", "same", None, None)
            .unwrap();
        assert!(resolve_target(&db, None, Some("same"), Path::new("/tmp")).is_err());
        assert!(resolve_target(&db, Some("/repo"), Some("/other/a"), Path::new("/tmp")).is_err());
    }

    #[test]
    fn resolve_target_branch_shared_across_repos_is_narrowed_by_workspace() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.put_workspace("/other", "Other", "repo").unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "same", None, None)
            .unwrap();
        db.put_worktree("other/a", "/other", "/other/a", "same", None, None)
            .unwrap();
        let target = resolve_target(&db, Some("/other"), Some("same"), Path::new("/tmp")).unwrap();
        assert_eq!(target.worktree.as_deref(), Some("/other/a"));
    }

    #[test]
    fn resolve_target_prefers_exact_nested_worktree_over_earlier_alias() {
        let temp = crate::testenv::symlinked_tempdir();
        let outer = temp.path().join("outer");
        let worktree = outer.join("inner");
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        let real_outer = temp.real_path().join("outer");
        let real_worktree = real_outer.join("inner");
        let recorded_outer = outer.to_string_lossy().into_owned();
        let recorded_inner = real_worktree.to_string_lossy().into_owned();

        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        // The outer alias is inserted first and also contains the cwd.
        db.put_worktree("repo/outer", "/repo", &recorded_outer, "outer", None, None)
            .unwrap();
        db.put_worktree("repo/inner", "/repo", &recorded_inner, "inner", None, None)
            .unwrap();
        let here = real_worktree.clone();
        let target = resolve_target(&db, None, None, &here).unwrap();
        assert_eq!(target.worktree.as_deref(), Some(recorded_inner.as_str()));
        let subdir_target = resolve_target(&db, None, None, &here.join("src")).unwrap();
        assert_eq!(
            subdir_target.worktree.as_deref(),
            Some(recorded_inner.as_str())
        );
    }

    #[test]
    fn resolve_target_prefers_deepest_workspace_containing_here() {
        let temp = crate::testenv::symlinked_tempdir();
        let outer = temp.path().join("outer");
        let inner = temp.real_path().join("outer").join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let recorded_outer = outer.to_string_lossy().into_owned();
        let recorded_inner = inner.to_string_lossy().into_owned();

        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace(&recorded_outer, "Outer", "repo").unwrap();
        db.put_workspace(&recorded_inner, "Inner", "repo").unwrap();
        let target = resolve_target(&db, None, None, &inner).unwrap();

        assert_eq!(target.repo_root, recorded_inner);
        assert!(target.worktree.is_none());
    }

    #[test]
    fn resolve_target_rejects_here_outside_registered_workspaces() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.put_worktree("repo/a", "/repo", "/deleted/a", "a", None, None)
            .unwrap();
        let here = tempfile::tempdir().unwrap();

        let error = resolve_target(&db, None, None, here.path()).unwrap_err();
        assert!(error.to_string().contains("not inside a thegn workspace"));
    }

    #[test]
    fn resolve_target_accepts_workspace_slug() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.slug_for_repo("/repo", "project").unwrap();
        let target = resolve_target(&db, Some("project"), None, Path::new("/tmp")).unwrap();
        assert_eq!(target.repo_root, "/repo");
        assert!(target.worktree.is_none());
    }

    #[test]
    fn workspace_stats_counts_only_cached_disk_rows() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        db.put_worktree("repo/b", "/repo", "/repo/b", "b", None, None)
            .unwrap();
        db.put_worktree_disk("/repo/a", 1_500, 0).unwrap();
        let fields = workspace_stats(&db, Path::new("/repo"), &LiveFacts::default(), 0);
        let disk = fields
            .iter()
            .find(|field| field.key == keys::STATS_DISK)
            .unwrap();
        assert_eq!(
            disk.shown,
            crate::info_model::Shown::Value("1.5 kB (1 of 2 measured)".into())
        );
    }

    #[test]
    fn pr_cache_for_another_branch_is_unknown() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "current", None, None)
            .unwrap();
        db.put_pr_cache(
            "/repo/a",
            "other",
            r#"{"kind":"no_pr","worktree":"/repo/a","branch":"other","fetched_at":42}"#,
        )
        .unwrap();
        let fields = worktree_fields(
            &db,
            Path::new("/repo"),
            Path::new("/repo/a"),
            &LiveFacts::default(),
            0,
        );
        let pr = fields
            .iter()
            .find(|field| field.key == keys::WORKTREE_PR)
            .unwrap();
        assert!(matches!(pr.shown, crate::info_model::Shown::Unknown(_)));
    }

    #[test]
    fn worktree_git_facts_are_not_measured_when_git_read_is_disabled() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        let fields = worktree_fields(
            &db,
            Path::new("/repo"),
            Path::new("/repo/a"),
            &LiveFacts {
                read_git: false,
                ..LiveFacts::default()
            },
            0,
        );

        for key in [keys::WORKTREE_DIRTY, keys::WORKTREE_AHEAD_BASE] {
            let field = fields.iter().find(|field| field.key == key).unwrap();
            assert_eq!(field.shown, crate::info_model::Shown::NotMeasured);
        }
    }

    #[test]
    fn worktree_git_facts_report_one_commit_ahead_of_base() {
        let dir = tempfile::tempdir().unwrap();
        committed_repo(dir.path());
        git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.path().join("fixture"), "second\n").expect("write fixture");
        git(dir.path(), &["add", "fixture"]);
        git(dir.path(), &["commit", "-q", "-m", "feature"]);

        let db = crate::db::Db::open_memory().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        db.put_worktree(&path, &path, &path, "feature", None, None)
            .unwrap();
        let fields = worktree_fields(
            &db,
            dir.path(),
            dir.path(),
            &LiveFacts {
                read_git: true,
                ..LiveFacts::default()
            },
            0,
        );

        let ahead = fields
            .iter()
            .find(|field| field.key == keys::WORKTREE_AHEAD_BASE)
            .unwrap();
        assert_eq!(
            ahead.shown,
            crate::info_model::Shown::Value("1".to_string())
        );
        let upstream = fields
            .iter()
            .find(|field| field.key == keys::WORKTREE_UPSTREAM)
            .unwrap();
        assert_eq!(upstream.shown, crate::info_model::Shown::Unset);
        let ahead_upstream = fields
            .iter()
            .find(|field| field.key == keys::WORKTREE_AHEAD_UPSTREAM)
            .unwrap();
        assert_eq!(ahead_upstream.shown, crate::info_model::Shown::NotMeasured);
    }

    #[test]
    fn worktree_base_count_failure_keeps_measured_dirty_and_upstream() {
        // The default branch is `main` via origin/HEAD, but `main` exists only as
        // `origin/main` locally, so `rev-list main...HEAD` fails. Only "Ahead base"
        // may turn unknown; Dirty and Upstream were measured fine.
        let dir = tempfile::tempdir().unwrap();
        committed_repo(dir.path());
        git(
            dir.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(
            dir.path(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        git(dir.path(), &["checkout", "-q", "-b", "feature"]);
        git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git",
            ],
        );
        git(
            dir.path(),
            &["update-ref", "refs/remotes/origin/feature", "HEAD"],
        );
        git(
            dir.path(),
            &["branch", "--set-upstream-to=origin/feature", "feature"],
        );
        git(dir.path(), &["branch", "-q", "-D", "main"]);
        std::fs::write(dir.path().join("fixture"), "dirty\n").expect("write fixture");

        let db = crate::db::Db::open_memory().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        db.put_worktree(&path, &path, &path, "feature", None, None)
            .unwrap();
        let fields = worktree_fields(
            &db,
            dir.path(),
            dir.path(),
            &LiveFacts {
                read_git: true,
                ..LiveFacts::default()
            },
            0,
        );
        let shown = |key: &str| {
            fields
                .iter()
                .find(|field| field.key == key)
                .unwrap()
                .shown
                .clone()
        };

        assert_eq!(
            shown(keys::WORKTREE_DIRTY),
            crate::info_model::Shown::Value("1".to_string())
        );
        assert!(
            matches!(
                shown(keys::WORKTREE_AHEAD_BASE),
                crate::info_model::Shown::Unknown(_)
            ),
            "ahead base should be unknown: {:?}",
            shown(keys::WORKTREE_AHEAD_BASE)
        );
        assert_eq!(
            shown(keys::WORKTREE_UPSTREAM),
            crate::info_model::Shown::Value("origin/feature".to_string())
        );
        assert_eq!(
            shown(keys::WORKTREE_AHEAD_UPSTREAM),
            crate::info_model::Shown::Value("0".to_string())
        );
    }

    #[test]
    fn missing_worktree_keeps_upstream_facts_unknown() {
        let repo = tempfile::tempdir().unwrap();
        committed_repo(repo.path());
        let missing = repo.path().join("gone");
        let db = crate::db::Db::open_memory().unwrap();
        let missing_path = missing.to_string_lossy().into_owned();
        let repo_path = repo.path().to_string_lossy().into_owned();
        db.put_worktree(
            &missing_path,
            &repo_path,
            &missing_path,
            "feature",
            None,
            None,
        )
        .unwrap();

        let fields = worktree_fields(
            &db,
            repo.path(),
            &missing,
            &LiveFacts {
                read_git: true,
                ..LiveFacts::default()
            },
            0,
        );
        let shown = |key: &str| {
            fields
                .iter()
                .find(|field| field.key == key)
                .unwrap()
                .shown
                .clone()
        };

        assert!(matches!(
            shown(keys::WORKTREE_UPSTREAM),
            crate::info_model::Shown::Unknown(_)
        ));
        assert!(matches!(
            shown(keys::WORKTREE_AHEAD_UPSTREAM),
            crate::info_model::Shown::Unknown(_)
        ));
    }

    #[test]
    fn measured_git_facts_reuse_the_failed_default_branch_probe() {
        // A failed default-branch probe is not memoized, so probing it again
        // for the measured git facts spawned git a second time. Count only
        // this thread's Git commands so parallel tests cannot disturb it.
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        committed_repo(wt.path());
        let db = crate::db::Db::open_memory().unwrap();
        let root_path = root.path().to_string_lossy().into_owned();
        let wt_path = wt.path().to_string_lossy().into_owned();
        db.put_worktree(&wt_path, &root_path, &wt_path, "main", None, None)
            .unwrap();
        let spawns = |read_git: bool| {
            let before = crate::util::thread_git_spawn_count();
            let fields = worktree_fields(
                &db,
                root.path(),
                wt.path(),
                &LiveFacts {
                    read_git,
                    ..LiveFacts::default()
                },
                0,
            );
            (crate::util::thread_git_spawn_count() - before, fields)
        };
        let (without_git, fields) = spawns(false);
        assert_eq!(
            without_git, 1,
            "a failed default-branch probe runs exactly one git command"
        );
        let base = fields
            .iter()
            .find(|field| field.key == keys::WORKTREE_BASE)
            .unwrap();
        assert!(
            matches!(base.shown, crate::info_model::Shown::Unknown(_)),
            "fixture must make the probe fail: {:?}",
            base.shown
        );
        let (with_git, _) = spawns(true);
        let before = crate::util::thread_git_spawn_count();
        drop(git_facts(Err("no base".to_string()), wt.path()));
        let measured = crate::util::thread_git_spawn_count() - before;
        assert_eq!(
            measured, 2,
            "measured facts run the status and upstream probes"
        );
        assert_eq!(
            with_git,
            without_git + measured,
            "reading git ran {with_git} commands; expected one probe plus the facts"
        );
        assert_eq!(
            with_git, 3,
            "one failed base probe plus two measured git facts"
        );
    }

    #[test]
    fn workspace_identity_scrubs_origin_credentials() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(
            dir.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://u:t@example.invalid/repo?access_token=fixture-secret",
            ],
        );
        let db = crate::db::Db::open_memory().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        db.put_workspace(&path, "Repo", "repo").unwrap();

        let origin = workspace_identity(&Config::default(), &db, dir.path())
            .into_iter()
            .find(|field| field.key == keys::WORKSPACE_ORIGIN)
            .unwrap();
        assert_eq!(
            origin.shown,
            crate::info_model::Shown::Value(
                "https://example.invalid/repo?access_token=***redacted***".to_string()
            )
        );
    }

    #[test]
    fn workspace_identity_reports_conflicting_repo_overlay_paths() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        let toml_path = dir.path().join(".thegn.toml");
        let yaml_path = dir.path().join(".thegn.yaml");
        std::fs::write(&toml_path, "[sandbox]\nenabled = true\n").unwrap();
        std::fs::write(&yaml_path, "sandbox:\n  enabled: true\n").unwrap();
        let db = crate::db::Db::open_memory().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        db.put_workspace(&path, "Repo", "repo").unwrap();

        let overlay = workspace_identity(&Config::default(), &db, dir.path())
            .into_iter()
            .find(|field| field.key == keys::WORKSPACE_REPO_OVERLAY)
            .unwrap();
        assert!(overlay.warn);
        assert!(matches!(
            overlay.shown,
            crate::info_model::Shown::Unknown(ref message)
                if message.contains(&toml_path.display().to_string())
                    && message.contains(&yaml_path.display().to_string())
        ));
    }

    #[test]
    fn merge_queue_error_detail_is_redacted() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        db.enqueue_merge("/repo/a", "a", "main").unwrap();
        db.update_merge_status(
            "/repo/a",
            "gate_error",
            None,
            None,
            Some("fatal: unable to access 'https://u:tok@github.com/a/b/'"),
        )
        .unwrap();

        let merge_queue = worktree_fields(
            &db,
            Path::new("/repo"),
            Path::new("/repo/a"),
            &LiveFacts::default(),
            0,
        )
        .into_iter()
        .find(|field| field.key == keys::WORKTREE_MERGE_QUEUE)
        .unwrap();
        match merge_queue.shown {
            crate::info_model::Shown::Value(value) => assert!(!value.contains("tok")),
            shown => panic!("expected merge queue value, got {shown:?}"),
        }
    }

    #[test]
    fn overrides_reports_worktree_env_backend_pick_and_zone() {
        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        db.set_worktree_env("/repo/a", "dev").unwrap();
        db.set_worktree_sandbox("/repo/a", "bwrap").unwrap();
        let zone = db.create_zone("client", 1).unwrap();
        db.assign_workspace_zone("/repo", Some(zone)).unwrap();

        let fields = overrides(
            &Config::default(),
            &db,
            Path::new("/repo"),
            Some(Path::new("/repo/a")),
        );
        assert!(fields.iter().any(|field| {
            field.key == keys::OVERRIDE_WORKTREE_ENV
                && field.shown == crate::info_model::Shown::Value("dev".to_string())
        }));
        assert!(fields.iter().any(|field| {
            field.key == keys::OVERRIDE_BACKEND_PICK
                && field.shown == crate::info_model::Shown::Value("bwrap".to_string())
        }));
        assert!(fields.iter().any(|field| {
            field.key == keys::OVERRIDE_ZONE
                && field.shown == crate::info_model::Shown::Value("client".to_string())
        }));
    }

    #[test]
    fn db_read_errors_are_unknown_not_unset() {
        let assert_unknown_warned = |fields: &[Field], key: &str| {
            let field = fields.iter().find(|field| field.key == key).unwrap();
            assert!(
                matches!(field.shown, crate::info_model::Shown::Unknown(ref why) if why.starts_with("state db read failed: ")),
                "{key}: expected unknown state db read failure, got {:?}",
                field.shown
            );
            assert!(field.warn, "{key}: should be warned, got {:?}", field.shown);
        };

        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.conn().execute_batch("DROP TABLE repo_slugs").unwrap();
        assert_unknown_warned(
            &workspace_identity(&Config::default(), &db, Path::new("/repo")),
            keys::WORKSPACE_SLUG,
        );

        let db = crate::db::Db::open_memory().unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        db.conn().execute_batch("DROP TABLE issue_links").unwrap();
        assert_unknown_warned(
            &worktree_fields(
                &db,
                Path::new("/repo"),
                Path::new("/repo/a"),
                &LiveFacts::default(),
                0,
            ),
            keys::WORKTREE_ISSUE,
        );

        let db = crate::db::Db::open_memory().unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        db.conn().execute_batch("DROP TABLE worktree_disk").unwrap();
        assert_unknown_warned(
            &worktree_fields(
                &db,
                Path::new("/repo"),
                Path::new("/repo/a"),
                &LiveFacts::default(),
                0,
            ),
            keys::WORKTREE_DISK,
        );

        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        db.conn().execute_batch("DROP TABLE worktrees").unwrap();
        let fields = overrides(
            &Config::default(),
            &db,
            Path::new("/repo"),
            Some(Path::new("/repo/a")),
        );
        for key in [
            keys::OVERRIDE_WORKTREE_ENV,
            keys::OVERRIDE_PROFILE_PIN,
            keys::OVERRIDE_BACKEND_PICK,
        ] {
            assert_unknown_warned(&fields, key);
        }

        let db = crate::db::Db::open_memory().unwrap();
        db.conn().execute_batch("DROP TABLE workspaces").unwrap();
        assert_unknown_warned(
            &overrides(&Config::default(), &db, Path::new("/repo"), None),
            keys::OVERRIDE_WORKSPACE_ENV,
        );
    }

    #[test]
    fn queue_dispatch_and_zone_read_errors_are_unknown() {
        let assert_unknown_warned = |fields: &[Field], key: &str| {
            let field = fields
                .iter()
                .find(|field| field.key == key)
                .unwrap_or_else(|| panic!("{key}: field missing"));
            assert!(
                matches!(field.shown, crate::info_model::Shown::Unknown(ref why) if why.starts_with("state db read failed: ")),
                "{key}: expected unknown state db read failure, got {:?}",
                field.shown
            );
            assert!(field.warn, "{key}: should be warned");
        };

        let db = crate::db::Db::open_memory().unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        db.conn()
            .execute_batch("DROP TABLE agent_dispatches; DROP TABLE merge_queue;")
            .unwrap();
        let fields = worktree_fields(
            &db,
            Path::new("/repo"),
            Path::new("/repo/a"),
            &LiveFacts::default(),
            0,
        );
        for key in [keys::WORKTREE_DISPATCH, keys::WORKTREE_MERGE_QUEUE] {
            assert_unknown_warned(&fields, key);
        }

        let db = crate::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "Repo", "repo").unwrap();
        db.put_worktree("repo/a", "/repo", "/repo/a", "a", None, None)
            .unwrap();
        db.conn().execute_batch("DROP TABLE zones").unwrap();
        assert_unknown_warned(
            &overrides(
                &Config::default(),
                &db,
                Path::new("/repo"),
                Some(Path::new("/repo/a")),
            ),
            keys::OVERRIDE_ZONE,
        );
    }

    #[test]
    fn sessions_for_filters_worktree_and_workspace_rows() {
        let all = vec![
            SessionRow {
                id: "a".into(),
                program: "claude".into(),
                worktree: Some("/repo/wt".into()),
                attached: 1,
            },
            SessionRow {
                id: "b".into(),
                program: "codex".into(),
                worktree: Some("/repo/other".into()),
                attached: 0,
            },
            SessionRow {
                id: "c".into(),
                program: "claude".into(),
                worktree: None,
                attached: 1,
            },
        ];
        assert_eq!(
            sessions_for(&all, Path::new("/repo"), &["/repo/wt".into()], None).len(),
            2
        );
        assert_eq!(
            sessions_for(&all, Path::new("/repo"), &[], Some(Path::new("/repo/wt"))).len(),
            1
        );
    }

    #[test]
    fn parse_count_reads_git_left_right_order() {
        assert_eq!(parse_count("2\t5").unwrap(), (2, 5));
    }
}
