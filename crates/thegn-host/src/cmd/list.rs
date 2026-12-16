//! `thegn list` — inventory of managed worktrees, reconciled against git.

use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::models::WorktreeView;
use thegn_core::remote::GitLoc;
use thegn_core::store::WorkspaceStore;
use thegn_core::{outln, repo, theme, util};

fn is_managed(path: &str, branch: &str, cfg: &Config) -> bool {
    // Component-wise: `~/.thegn/worktrees` must not claim a sibling
    // `~/.thegn/worktrees-old/x` the way a string prefix did.
    Path::new(path).starts_with(&cfg.worktrees_dir)
        || path.contains("/.worktrees/")
        || branch.starts_with(&cfg.branch_prefix)
}

fn age_label(created_at: i64) -> String {
    if created_at <= 0 {
        "?".to_string()
    } else {
        util::age(created_at)
    }
}

fn merge_gone_listing(out: &mut Vec<WorktreeView>, mut gone: WorktreeView) {
    if let Some(listed) = out.iter_mut().find(|listed| listed.path == gone.path) {
        listed.folder_gone = true;
    } else {
        gone.folder_gone = true;
        out.push(gone);
    }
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

    let mut repos = db.known_repos()?;
    repos.sort();
    repos.dedup();

    let mut out = Vec::new();
    for repo_path in repos {
        let name = sessions
            .get(&repo_path)
            .cloned()
            .unwrap_or_else(|| repo::repo_name_from_path(Path::new(&repo_path)));
        let base = match thegn_core::worktree::default_branch_checked(Path::new(&repo_path)) {
            Ok(branch) => Some(branch),
            Err(why) => {
                thegn_core::msg::warn(&format!(
                    "could not read the default branch of {repo_path}: {why}; ahead/behind are not shown for its worktrees"
                ));
                None
            }
        };
        let Some(worktrees) = util::worktree_branches(Path::new(&repo_path)) else {
            continue;
        };
        for (wt_path, wt_branch) in worktrees {
            let wt_branch = wt_branch.as_deref().unwrap_or("");
            if wt_path != repo_path && is_managed(&wt_path, wt_branch, cfg) {
                out.push(view(
                    &wt_path,
                    wt_branch,
                    &name,
                    &repo_path,
                    base.as_deref(),
                    &meta,
                ));
            }
        }
    }
    let mut ambient_cache = HashMap::new();
    let mut git_cache = HashMap::new();
    for row in registry {
        let is_remote = crate::hydrate::row_is_remote_effective(
            db,
            cfg,
            &row.location,
            row.env_name.as_deref(),
            &row.repo_root,
            &mut ambient_cache,
        );
        if is_remote {
            continue;
        }
        let checkout_present = crate::hydrate::checkout_present(&row.worktree, &row.repo_root);
        let path_exists = Path::new(&row.worktree).try_exists().unwrap_or(true);
        let git_listed =
            crate::hydrate::row_is_git_listed(&row.repo_root, &row.worktree, &mut git_cache);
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
    meta: &HashMap<String, (i64, String)>,
) -> WorktreeView {
    let p = Path::new(path);
    let exists = p.is_dir();
    let mut dirty = 0;
    let mut ahead = 0;
    let mut behind = 0;
    if exists {
        match dirty_count(p) {
            Ok(count) => dirty = count,
            Err(why) => tracing::warn!(
                target: "thegn::list",
                path = %p.display(),
                "could not read worktree status: {why}"
            ),
        }
        if let Some(base) = base {
            match count_pair(p, base) {
                Ok((behind_count, ahead_count)) => {
                    behind = behind_count;
                    ahead = ahead_count;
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

fn parse_left_right(text: &str) -> Option<(i64, i64)> {
    let mut counts = text.split_whitespace();
    let behind = counts.next()?.parse().ok()?;
    let ahead = counts.next()?.parse().ok()?;
    if counts.next().is_some() {
        return None;
    }
    Some((behind, ahead))
}

fn count_pair(path: &Path, base: &str) -> Result<(i64, i64), String> {
    let output = GitLoc::Local(path.to_path_buf())
        .git_text(&[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...HEAD"),
        ])
        .map_err(|error| format!("could not read rev-list counts: {error}"))?;
    parse_left_right(&output).ok_or_else(|| format!("invalid rev-list count output: {output:?}"))
}

fn dirty_count(path: &Path) -> Result<i64, String> {
    let output = GitLoc::Local(path.to_path_buf())
        .git_text(&["status", "--porcelain"])
        .map_err(|error| format!("could not read git status: {error}"))?;
    Ok(output.lines().filter(|line| !line.is_empty()).count() as i64)
}

pub fn run(cfg: &Config, json: bool) -> Result<()> {
    let db = Db::open()?;
    run_with_db(cfg, json, &db)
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
            format!(
                "{} {}",
                theme::glyph_square(
                    &theme::agent_glyph(&r.agent, crate::caps::agent_glyph_style()),
                    hue,
                ),
                c(hue, &r.agent)
            )
        } else {
            r.agent.clone()
        };
        let branch_label = if r.folder_gone {
            let prefix: String = r.branch.chars().take(10).collect();
            let ellipsis = if r.branch.chars().count() > 10 {
                "…"
            } else {
                ""
            };
            format!("{prefix}{ellipsis} [folder gone]")
        } else {
            r.branch.clone()
        };
        outln!(
            "{} {} {} {} {} {}  {}",
            c(theme::TEXT, &format!("{:<16.16}", r.workspace)),
            c(
                if r.folder_gone { theme::GHOST } else { &accent },
                &format!("{:<26.26}", branch_label),
            ),
            c(theme::DIM, &format!("{:>5}", age_label(r.created_at))),
            ahead,
            behind,
            files,
            agent
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        age_label, count_pair, dirty_count, is_managed, merge_gone_listing, parse_left_right,
    };
    use std::path::Path;
    use thegn_core::models::WorktreeView;

    #[test]
    fn zero_created_at_is_rendered_as_unknown_age() {
        assert_eq!(age_label(0), "?");
        assert_eq!(age_label(-1), "?");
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
    fn parse_left_right_reads_behind_then_ahead() {
        assert_eq!(parse_left_right("2\t5"), Some((2, 5)));
        assert_eq!(parse_left_right("0 0"), Some((0, 0)));
        assert_eq!(parse_left_right(""), None);
        assert_eq!(parse_left_right("x y"), None);
        assert_eq!(parse_left_right("1"), None);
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

    fn committed_repo(dir: &Path) {
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("fixture"), "first\n").expect("write fixture");
        git(dir, &["add", "fixture"]);
        git(dir, &["commit", "-q", "-m", "initial"]);
    }

    #[test]
    fn dirty_count_and_pair_read_a_real_repo() {
        let dir = tempfile::tempdir().expect("temporary repo");
        committed_repo(dir.path());
        std::fs::write(dir.path().join("untracked"), "content\n").expect("write untracked file");

        assert_eq!(dirty_count(dir.path()), Ok(1));
        assert_eq!(count_pair(dir.path(), "HEAD"), Ok((0, 0)));
    }

    #[test]
    fn count_pair_reports_a_missing_base_instead_of_zero() {
        let dir = tempfile::tempdir().expect("temporary repo");
        committed_repo(dir.path());

        assert!(count_pair(dir.path(), "no-such-branch").is_err());
    }

    #[test]
    fn dirty_count_on_a_non_repository_is_an_error() {
        let dir = tempfile::tempdir_in("/tmp").expect("temporary non-repository");

        assert!(dirty_count(dir.path()).is_err());
    }
}
