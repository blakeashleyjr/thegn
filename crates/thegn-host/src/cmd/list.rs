//! `thegn list` — inventory of managed worktrees, reconciled against git.

use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::models::WorktreeView;
use thegn_core::store::WorkspaceStore;
use thegn_core::{outln, repo, theme, util};

fn is_managed(path: &str, branch: &str, cfg: &Config) -> bool {
    // Component-wise: `~/.thegn/worktrees` must not claim a sibling
    // `~/.thegn/worktrees-old/x` the way a string prefix did.
    Path::new(path).starts_with(&cfg.worktrees_dir)
        || path.contains("/.worktrees/")
        || branch.starts_with(&cfg.branch_prefix)
}

/// A worktree this instance made stays managed after its `worktrees_dir` or
/// `branch_prefix` changes.
pub(super) fn is_ours(root: &Path, path: &str) -> bool {
    use thegn_core::worktree_owner::{Ownership, ownership};
    ownership(root, Path::new(path)) == Ownership::Ours
}

fn age_label(created_at: i64) -> String {
    if created_at <= 0 {
        "?".to_string()
    } else {
        util::age(created_at)
    }
}

fn count_as_i64(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

fn merge_gone_listing(out: &mut Vec<WorktreeView>, mut gone: WorktreeView) {
    if let Some(listed) = out.iter_mut().find(|listed| listed.path == gone.path) {
        listed.folder_gone = true;
    } else {
        gone.folder_gone = true;
        out.push(gone);
    }
}

fn read_git_listings(
    repos: &[String],
    mut read: impl FnMut(&Path) -> Option<Vec<(String, Option<String>)>>,
) -> HashMap<String, Option<HashMap<PathBuf, Option<String>>>> {
    repos
        .iter()
        .map(|repo_path| {
            let listed = read(Path::new(repo_path)).map(|worktrees| {
                worktrees
                    .into_iter()
                    .map(|(path, branch)| (PathBuf::from(path), branch))
                    .collect()
            });
            (repo_path.clone(), listed)
        })
        .collect()
}

/// All thegn-managed worktrees across known repos, with live git status.
pub(crate) fn collect_with_db(cfg: &Config, db: &Db) -> Result<Vec<WorktreeView>> {
    let registry = db.worktrees()?;
    let meta: HashMap<String, (i64, String)> = registry
        .iter()
        .map(|w| (w.worktree.clone(), (w.created_at, w.agent.clone())))
        .collect();

    let sessions: HashMap<String, String> = db
        .workspaces()?
        .into_iter()
        .map(|w| (w.repo_path, w.name))
        .collect();

    let mut ambient_cache = HashMap::new();
    let mut local_registry_repos = HashSet::new();
    let mut remote_registry_repos = HashSet::new();
    let mut remote_registry_paths = HashSet::new();
    for row in &registry {
        if crate::hydrate::row_is_remote_effective(
            db,
            cfg,
            &row.location,
            row.env_name.as_deref(),
            &row.repo_root,
            &mut ambient_cache,
        ) {
            remote_registry_repos.insert(row.repo_root.clone());
            remote_registry_paths.insert(row.worktree.clone());
        } else {
            local_registry_repos.insert(row.repo_root.clone());
        }
    }
    let session_repos: HashSet<_> = sessions.keys().map(String::as_str).collect();
    let recent_repos: HashSet<_> = db.recent_repos(i64::MAX)?.into_iter().collect();

    let mut repos = db.known_repos()?;
    repos.retain(|repo| {
        !remote_registry_repos.contains(repo.as_str())
            || local_registry_repos.contains(repo)
            || session_repos.contains(repo.as_str())
            || recent_repos.contains(repo)
    });
    repos.sort();
    repos.dedup();

    // One worktree listing serves both the display rows and gone-folder
    // reconciliation. `None` means Git could not prove membership; preserve
    // the existing fail-safe and treat that registry row as still listed.
    let git_listings = read_git_listings(&repos, util::worktree_branches);
    let backend = thegn_svc::git::backend_for(cfg.git.backend);

    let mut out = Vec::new();
    for repo_path in &repos {
        let name = sessions
            .get(repo_path)
            .cloned()
            .unwrap_or_else(|| repo::repo_name_from_path(Path::new(repo_path)));
        let Some(worktrees) = git_listings.get(repo_path).and_then(Option::as_ref) else {
            continue;
        };
        let base = match thegn_core::worktree::default_branch_checked(Path::new(repo_path)) {
            Ok(branch) => Some(branch),
            Err(why) => {
                tracing::warn!(
                    target: "thegn::list",
                    repo = %repo_path,
                    "could not read default branch for worktree counts: {why}"
                );
                None
            }
        };
        for (path, branch) in worktrees {
            let wt_path = path.to_string_lossy().into_owned();
            let wt_branch = branch.as_deref().unwrap_or("");
            if !remote_registry_paths.contains(&wt_path)
                && wt_path != repo_path.as_str()
                && (is_managed(&wt_path, wt_branch, cfg) || is_ours(Path::new(repo_path), &wt_path))
            {
                out.push(view(
                    &wt_path,
                    wt_branch,
                    &name,
                    repo_path.as_str(),
                    base.as_deref(),
                    backend.as_ref(),
                    &meta,
                ));
            }
        }
    }
    for row in registry {
        if remote_registry_paths.contains(&row.worktree)
            || !local_registry_repos.contains(&row.repo_root)
        {
            continue;
        }
        let checkout_present = crate::hydrate::checkout_present(&row.worktree, &row.repo_root);
        let path_exists = Path::new(&row.worktree).try_exists().unwrap_or(true);
        let git_listed = git_listings
            .get(&row.repo_root)
            .and_then(Option::as_ref)
            .map(|paths| paths.contains_key(Path::new(&row.worktree)))
            .unwrap_or(true);
        if !crate::hydrate::is_folder_gone(false, checkout_present, path_exists, git_listed) {
            continue;
        }
        let workspace = sessions
            .get(&row.repo_root)
            .cloned()
            .unwrap_or_else(|| repo::repo_name_from_path(Path::new(&row.repo_root)));
        let gone = view(
            &row.worktree,
            &row.branch,
            &workspace,
            &row.repo_root,
            None,
            backend.as_ref(),
            &meta,
        );
        merge_gone_listing(&mut out, gone);
    }
    Ok(out)
}

fn view(
    path: &str,
    branch: &str,
    workspace: &str,
    repo_path: &str,
    base: Option<&str>,
    backend: &dyn thegn_svc::git::GitBackend,
    meta: &HashMap<String, (i64, String)>,
) -> WorktreeView {
    let p = Path::new(path);
    let exists = p.is_dir();
    let mut dirty = 0;
    let mut ahead = 0;
    let mut behind = 0;
    if exists {
        let loc = thegn_core::remote::GitLoc::Local(p.to_path_buf());
        match backend.status_count(&loc) {
            Ok(count) => dirty = count_as_i64(count),
            Err(why) => tracing::warn!(
                target: "thegn::list",
                path = %p.display(),
                "could not read worktree status: {why}"
            ),
        }
        if let Some(base) = base {
            match backend.ahead_behind_from_base(&loc, base) {
                Ok((ahead_count, behind_count)) => {
                    ahead = count_as_i64(ahead_count);
                    behind = count_as_i64(behind_count);
                }
                Err(why) => tracing::warn!(
                    target: "thegn::list",
                    path = %p.display(),
                    "could not read worktree ahead/behind counts: {why}"
                ),
            }
        }
    }
    let (created_at, agent) = meta.get(path).cloned().unwrap_or((0, String::new()));
    WorktreeView {
        workspace: workspace.to_string(),
        repo: repo_path.to_string(),
        path: path.to_string(),
        branch: branch.to_string(),
        agent,
        dirty,
        ahead,
        behind,
        created_at,
        exists,
        folder_gone: false,
    }
}

pub fn run(cfg: &Config, json: bool) -> Result<()> {
    let db = Db::open()?;
    run_with_db(cfg, json, &db)
}

/// Render one human listing row with every untrusted field made terminal-safe.
fn format_row(r: &WorktreeView, tty: bool, accent: &str) -> String {
    use thegn_core::pipeline_report::display_cell;

    let c = |on: &str, s: &str| -> String {
        if tty {
            format!("\x1b[38;2;{on}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    };
    let ahead = if r.ahead > 0 {
        c(theme::GREEN, &format!("{:>4}", r.ahead))
    } else {
        c(theme::GHOST, &format!("{:>4}", r.ahead))
    };
    let behind = if r.behind > 0 {
        c(theme::RED, &format!("{:>4}", r.behind))
    } else {
        c(theme::GHOST, &format!("{:>4}", r.behind))
    };
    let files = if r.dirty > 0 {
        c(theme::AMBER, &format!("{:>6}", r.dirty))
    } else {
        c(theme::GHOST, &format!("{:>6}", r.dirty))
    };
    let agent = if r.agent.is_empty() {
        String::new()
    } else if tty {
        let hue = theme::agent_hue(&r.agent);
        let glyph = display_cell(&theme::agent_glyph(
            &r.agent,
            crate::caps::agent_glyph_style(),
        ));
        format!(
            "{} {}",
            theme::glyph_square(&glyph, hue),
            c(hue, &display_cell(&r.agent))
        )
    } else {
        display_cell(&r.agent)
    };
    let branch_label = if r.folder_gone {
        let prefix: String = r.branch.chars().take(10).collect();
        let ellipsis = if r.branch.chars().count() > 10 {
            "…"
        } else {
            ""
        };
        display_cell(&format!("{prefix}{ellipsis} [folder gone]"))
    } else {
        display_cell(&r.branch)
    };
    format!(
        "{} {} {} {} {} {}  {}",
        c(
            theme::TEXT,
            &format!("{:<16.16}", display_cell(&r.workspace))
        ),
        c(
            if r.folder_gone { theme::GHOST } else { accent },
            &format!("{:<26.26}", branch_label),
        ),
        c(theme::DIM, &format!("{:>5}", age_label(r.created_at))),
        ahead,
        behind,
        files,
        agent
    )
}

pub(crate) fn run_with_db(cfg: &Config, json: bool, db: &Db) -> Result<()> {
    use std::io::IsTerminal;

    let rows = collect_with_db(cfg, db)?;
    if json {
        return super::emit_json(&rows);
    }
    if rows.is_empty() {
        outln!("No worktrees yet. Press Alt-W to open a project, Alt-w for a worktree.");
        return Ok(());
    }

    let tty = std::io::stdout().is_terminal();
    let accent = cfg.accent_rgb();
    let c = |on: &str, s: &str| -> String {
        if tty {
            format!("\x1b[38;2;{on}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    };

    outln!(
        "{}",
        c(
            theme::FAINT,
            &format!(
                "{:<16} {:<26} {:>5} {:>4} {:>4} {:>6}  AGENT",
                "WORKSPACE", "BRANCH", "AGE", "+", "-", "FILES"
            )
        )
    );
    for r in rows {
        outln!("{}", format_row(&r, tty, &accent));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{age_label, format_row, is_managed, merge_gone_listing};
    use std::path::Path;
    use thegn_core::models::WorktreeView;
    use thegn_core::pipeline_report::is_format_control;

    #[test]
    fn zero_created_at_is_rendered_as_unknown_age() {
        assert_eq!(age_label(0), "?");
        assert_eq!(age_label(-1), "?");
    }

    fn strip_theme_sgr(line: &str) -> String {
        let mut visible = String::new();
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '\x1b' {
                visible.push(c);
                continue;
            }
            assert_eq!(chars.next(), Some('['), "unexpected escape in {line:?}");
            let mut params = String::new();
            loop {
                let param = chars.next().expect("unterminated escape");
                if param == 'm' {
                    break;
                }
                assert!(
                    param.is_ascii_digit() || param == ';',
                    "unexpected escape parameter in {line:?}"
                );
                params.push(param);
            }
            assert!(
                params == "0" || params.starts_with("38;2;") || params.starts_with("48;2;"),
                "unexpected SGR {params:?} in {line:?}"
            );
        }
        visible
    }

    #[test]
    fn human_listing_neutralizes_untrusted_row_text() {
        let row = WorktreeView {
            workspace: "repo\u{202e}\x1b[31m".into(),
            repo: "/repo".into(),
            path: "/repo/.worktrees/feature".into(),
            branch: "tg/\u{202e}evil\x1b]0;t\x07".into(),
            agent: "\u{0600}codex\u{202e}\x1b[31m".into(),
            dirty: 1,
            ahead: 2,
            behind: 3,
            created_at: 1,
            exists: true,
            folder_gone: false,
        };
        for tty in [false, true] {
            let line = format_row(&row, tty, thegn_core::theme::TEXT);
            let visible = if tty {
                assert!(line.contains('\x1b'), "expected intentional ANSI styling");
                strip_theme_sgr(&line)
            } else {
                assert!(!line.contains('\x1b'), "plain listing must not style");
                line
            };
            assert!(visible.contains("repo"), "{visible:?}");
            assert!(
                !visible
                    .chars()
                    .any(|c| c.is_control() || is_format_control(c)),
                "{visible:?}"
            );
        }
    }

    #[test]
    fn is_managed_matches_worktrees_dir_by_path_component() {
        let cfg = thegn_core::config::Config {
            worktrees_dir: "/home/build-host-1/.thegn/worktrees".into(),
            branch_prefix: "tg/".into(),
            ..Default::default()
        };
        assert!(is_managed(
            "/home/build-host-1/.thegn/worktrees/repo/x",
            "feature",
            &cfg
        ));
        assert!(is_managed(
            "/home/build-host-1/.thegn/worktrees",
            "feature",
            &cfg
        ));
        // A sibling directory sharing the string prefix is not managed.
        assert!(!is_managed(
            "/home/build-host-1/.thegn/worktrees-old/repo/x",
            "feature",
            &cfg
        ));
        // The other two signals still apply.
        assert!(is_managed("/src/repo/.worktrees/x", "feature", &cfg));
        assert!(is_managed("/elsewhere/x", "tg/feature", &cfg));
    }

    #[test]
    fn list_count_projection_does_not_cap_counts_above_sidebar_limit() {
        assert_eq!(super::count_as_i64(1_001), 1_001);
    }

    #[test]
    fn repo_listing_is_read_once_and_index_reconciles_live_and_missing_rows() {
        let repos = vec!["/repo".to_string()];
        let mut reads = 0;
        let listings = super::read_git_listings(&repos, |_| {
            reads += 1;
            Some(vec![
                (
                    "/repo/.worktrees/live".to_string(),
                    Some("live".to_string()),
                ),
                (
                    "/repo/.worktrees/missing".to_string(),
                    Some("missing".to_string()),
                ),
            ])
        });

        let paths = listings.get("/repo").and_then(Option::as_ref).unwrap();
        assert!(paths.contains_key(Path::new("/repo/.worktrees/live")));
        assert!(!paths.contains_key(Path::new("/repo/.worktrees/gone")));
        assert_eq!(reads, 1);
    }

    #[test]
    fn list_uses_configured_cli_backend_and_skips_remote_checkout() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let repo = dir.path().join("repo");
        let worktrees = repo.join(".worktrees");
        std::fs::create_dir_all(&worktrees).expect("create worktree directory");
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("seed"), "seed\n").expect("write seed file");
        git(&repo, &["add", "seed"]);
        git(&repo, &["commit", "-q", "-m", "seed"]);
        let local = worktrees.join("local").to_string_lossy().into_owned();
        let remote = worktrees.join("remote").to_string_lossy().into_owned();
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "local", &local, "main"],
        );
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "remote", &remote, "main"],
        );

        let root = repo.to_str().expect("repo path is UTF-8");
        let db = thegn_core::db::Db::open_memory().expect("open in-memory DB");
        use thegn_core::store::WorkspaceStore;
        db.put_workspace(root, "repo", "repo")
            .expect("register repo");
        db.put_worktree("repo/local", root, &local, "local", None, None)
            .expect("register local checkout");
        db.put_worktree(
            "repo/remote",
            root,
            &remote,
            "remote",
            Some("remote-placement"),
            None,
        )
        .expect("register remote checkout");

        let mut cfg = thegn_core::config::Config::default();
        cfg.git.backend = thegn_core::config::GitBackendKind::Cli;
        let rows = super::collect_with_db(&cfg, &db).expect("collect worktree list");

        assert!(rows.iter().any(|row| row.path == local));
        assert!(rows.iter().all(|row| row.path != remote));
    }

    #[test]
    fn gone_registry_projection_marks_existing_git_listing_once() {
        let view = |folder_gone| WorktreeView {
            workspace: "repo".into(),
            repo: "/repo".into(),
            path: "/repo/.worktrees/stale".into(),
            branch: "topic".into(),
            agent: String::new(),
            dirty: 0,
            ahead: 0,
            behind: 0,
            created_at: 1,
            exists: true,
            folder_gone,
        };
        let mut rows = vec![view(false)];

        merge_gone_listing(&mut rows, view(true));

        assert_eq!(rows.len(), 1);
        assert!(rows[0].folder_gone);
    }

    #[expect(clippy::disallowed_methods, reason = "test fixture invokes git")]
    fn git(dir: &Path, args: &[&str]) {
        let output = thegn_core::util::git_cmd(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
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

    #[test]
    fn list_view_reads_uncapped_status_and_base_counts_from_selected_backend() {
        let dir = tempfile::tempdir().expect("temporary repo");
        git(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("fixture"), "first\n").expect("write fixture");
        git(dir.path(), &["add", "fixture"]);
        git(dir.path(), &["commit", "-q", "-m", "initial"]);
        std::fs::write(dir.path().join("untracked"), "content\n").expect("write untracked file");

        let row = super::view(
            dir.path().to_str().expect("fixture path is UTF-8"),
            "main",
            "repo",
            dir.path().to_str().expect("fixture path is UTF-8"),
            Some("main"),
            thegn_svc::git::backend_for(thegn_core::config::GitBackendKind::Gix).as_ref(),
            &std::collections::HashMap::new(),
        );

        assert_eq!(row.dirty, 1);
        assert_eq!(row.ahead, 0);
        assert_eq!(row.behind, 0);
    }

    #[test]
    fn list_view_keeps_status_when_commit_metadata_is_unavailable() {
        let dir = tempfile::tempdir().expect("temporary repo");
        git(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("untracked"), "content\n").expect("write untracked file");

        let backend = thegn_svc::git::backend_for(thegn_core::config::GitBackendKind::Gix);
        let row = super::view(
            dir.path().to_str().expect("fixture path is UTF-8"),
            "main",
            "repo",
            dir.path().to_str().expect("fixture path is UTF-8"),
            None,
            backend.as_ref(),
            &std::collections::HashMap::new(),
        );

        assert_eq!(row.dirty, 1);
        assert_eq!(row.ahead, 0);
        assert_eq!(row.behind, 0);
    }

    #[test]
    fn list_view_does_not_cap_large_dirty_counts() {
        let dir = tempfile::tempdir().expect("temporary repo");
        git(dir.path(), &["init", "-q", "-b", "main"]);
        for index in 0..1_001 {
            std::fs::write(dir.path().join(format!("untracked-{index}")), "content\n")
                .expect("write untracked file");
        }

        let backend = thegn_svc::git::backend_for(thegn_core::config::GitBackendKind::Gix);
        let row = super::view(
            dir.path().to_str().expect("fixture path is UTF-8"),
            "main",
            "repo",
            dir.path().to_str().expect("fixture path is UTF-8"),
            None,
            backend.as_ref(),
            &std::collections::HashMap::new(),
        );

        assert_eq!(row.dirty, 1_001);
    }

    #[test]
    fn list_view_counts_detached_head_against_repo_base() {
        let dir = tempfile::tempdir().expect("temporary repo");
        git(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("first"), "first\n").expect("write first commit");
        git(dir.path(), &["add", "first"]);
        git(dir.path(), &["commit", "-q", "-m", "first"]);
        std::fs::write(dir.path().join("second"), "second\n").expect("write second commit");
        git(dir.path(), &["add", "second"]);
        git(dir.path(), &["commit", "-q", "-m", "second"]);
        git(dir.path(), &["checkout", "-q", "--detach", "HEAD~1"]);

        let backend = thegn_svc::git::backend_for(thegn_core::config::GitBackendKind::Gix);
        let row = super::view(
            dir.path().to_str().expect("fixture path is UTF-8"),
            "HEAD",
            "repo",
            dir.path().to_str().expect("fixture path is UTF-8"),
            Some("main"),
            backend.as_ref(),
            &std::collections::HashMap::new(),
        );

        assert_eq!(row.ahead, 0);
        assert_eq!(row.behind, 1);
    }

    #[test]
    fn list_view_preserves_nonzero_ahead_and_behind_counts() {
        let dir = tempfile::tempdir().expect("temporary repo");
        git(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("first"), "first\n").expect("write first commit");
        git(dir.path(), &["add", "first"]);
        git(dir.path(), &["commit", "-q", "-m", "first"]);
        git(dir.path(), &["checkout", "-q", "-b", "topic"]);
        std::fs::write(dir.path().join("topic"), "topic\n").expect("write topic commit");
        git(dir.path(), &["add", "topic"]);
        git(dir.path(), &["commit", "-q", "-m", "topic"]);
        git(dir.path(), &["checkout", "-q", "main"]);
        std::fs::write(dir.path().join("main"), "main\n").expect("write main commit");
        git(dir.path(), &["add", "main"]);
        git(dir.path(), &["commit", "-q", "-m", "main"]);
        git(dir.path(), &["checkout", "-q", "topic"]);

        let backend = thegn_svc::git::backend_for(thegn_core::config::GitBackendKind::Gix);
        let row = super::view(
            dir.path().to_str().expect("fixture path is UTF-8"),
            "topic",
            "repo",
            dir.path().to_str().expect("fixture path is UTF-8"),
            Some("main"),
            backend.as_ref(),
            &std::collections::HashMap::new(),
        );

        assert_eq!(row.ahead, 1);
        assert_eq!(row.behind, 1);
    }
}
