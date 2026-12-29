//! `thegn program <action>` — manage programs: named groups of projects
//! (repos) worked on together as one feature spanning several repos. This is the
//! grouping layer ABOVE projects; it carries NO policy (assigning a program
//! never re-scopes credentials/egress/budget/sandbox — that is `thegn zone`'s
//! job). Membership is DB-tracked, never path-inferred.
//!
//! NB: this is distinct from a *tracker* "project" (`[issues] project_key` /
//! `project_id`, provider-side issue-tracker data). `thegn program` groups repos.
//! See [`thegn_core::project`] for the pure feature-branch/plan logic.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::store::{ProjectDeleteOutcome, ProjectStore, WorkspaceStore};
use thegn_core::{outln, repo, util};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List programs and their member counts.
    List {
        /// Emit one JSON array instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Create a program.
    Create { name: String },
    /// Rename a program.
    Rename { name: String, new_name: String },
    /// Delete a program (refuses if it has members unless `--force`).
    Rm {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Assign a repo/project to a program (use `none` to unassign).
    Assign {
        /// Project name, or `none`/`-` to unassign.
        project: String,
        /// Repo path (defaults to the current directory's repo root).
        repo: Option<String>,
    },
}

pub fn run(_cfg: &Config, action: Action) -> Result<()> {
    let db = Db::open()?;
    match action {
        Action::List { json } => {
            let projects = db.list_projects()?;
            if json {
                #[derive(serde::Serialize)]
                struct ProjectJson<'a> {
                    name: &'a str,
                    members: i64,
                    position: i64,
                }
                let out: Vec<ProjectJson> = projects
                    .iter()
                    .map(|p| ProjectJson {
                        name: &p.name,
                        members: p.member_count,
                        position: p.position,
                    })
                    .collect();
                return super::emit_json(&out);
            }
            if projects.is_empty() {
                outln!("(no programs)");
            }
            for p in projects {
                outln!("{}  ({} member(s))", p.name, p.member_count);
            }
        }
        Action::Create { name } => {
            db.create_project(&name, util::now())?;
            outln!("created program {name}");
        }
        Action::Rename { name, new_name } => {
            if !db.rename_project_by_name(&name, &new_name)? {
                bail!("no program named {name:?} (create it with `program create {name}`)");
            }
            outln!("renamed program {name} → {new_name}");
        }
        Action::Rm { name, force } => match db.delete_project_by_name(&name, force)? {
            Some(ProjectDeleteOutcome::Deleted) => outln!("deleted program {name}"),
            Some(ProjectDeleteOutcome::RefusedNonEmpty(n)) => {
                bail!("program {name} still has {n} member(s); reassign them or pass --force")
            }
            None => bail!("no program named {name:?} (create it with `program create {name}`)"),
        },
        Action::Assign { repo, project } => {
            if project.eq_ignore_ascii_case("none") || project == "-" {
                // Unassigning stays lenient: a repo deleted since it was
                // assigned is still unassignable by the path it was stored as.
                let root = unassign_root_arg(repo)?;
                let root_s = root.to_string_lossy().to_string();
                db.assign_workspace_project(&root_s, None)?;
                outln!("unassigned {} from its program", root.display());
            } else {
                let root = repo_root_arg(repo)?;
                assign_to_program(&db, &root, &project)?;
                outln!("assigned {} → program {project}", root.display());
            }
        }
    }
    Ok(())
}

/// Register (or refresh) the checkout and assign it to the named program in one
/// immediate transaction. The repo metadata is computed before taking the write
/// lock; an unknown program name fails inside the closure so registration rolls
/// back and the ledger is unchanged.
fn assign_to_program(db: &Db, root: &Path, project: &str) -> Result<()> {
    let root_s = root.to_string_lossy().to_string();
    let name = repo::repo_name(root);
    db.transaction_immediate(|db| {
        // Ensure a workspaces row exists (a repo not yet opened as a
        // workspace has none, so the assignment would hit 0 rows).
        db.put_workspace(&root_s, &name, "repo")?;
        if !db.assign_workspace_project_by_name(&root_s, project)? {
            bail!("no program named {project:?} (create it with `program create {project}`)");
        }
        Ok(())
    })
}

/// The main checkout of the repo at `path` (default: the current directory).
/// A path that is not inside a git repository is refused: storing it would
/// create a bogus `repo` workspace row (possibly a relative or missing path).
fn repo_root_arg(path: Option<String>) -> Result<PathBuf> {
    let start = repo_start_arg(path)?;
    repo::main_worktree(&start).ok_or_else(|| {
        anyhow::anyhow!(
            "{} is not inside a git repository; nothing was assigned",
            start.display()
        )
    })
}

fn unassign_root_arg(path: Option<String>) -> Result<PathBuf> {
    let start = repo_start_arg(path)?;
    Ok(repo::main_worktree(&start).unwrap_or(start))
}

fn repo_start_arg(path: Option<String>) -> Result<PathBuf> {
    match path {
        Some(path) if path.is_empty() => bail!("repo path cannot be empty"),
        Some(path) => Ok(PathBuf::from(path)),
        None => std::env::current_dir().context("reading the current directory"),
    }
}

#[cfg(test)]
mod tests {
    use super::{assign_to_program, repo_root_arg, unassign_root_arg};
    use thegn_core::db::Db;
    use thegn_core::store::{ProjectStore, WorkspaceStore};

    #[test]
    fn assign_refuses_a_path_outside_any_repository() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not-a-repo");
        let error = repo_root_arg(Some(missing.display().to_string())).unwrap_err();
        assert!(
            error.to_string().contains("is not inside a git repository"),
            "{error}"
        );
        let error = repo_root_arg(Some(dir.path().display().to_string())).unwrap_err();
        assert!(
            error.to_string().contains("nothing was assigned"),
            "{error}"
        );
    }

    #[test]
    fn assign_rejects_an_explicit_empty_path_but_defaults_to_current_repo() {
        assert!(repo_root_arg(None).is_ok());
        let error = repo_root_arg(Some(String::new())).unwrap_err();
        assert!(error.to_string().contains("repo path cannot be empty"));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates an isolated git repository fixture"
    )]
    fn unassign_uses_the_stored_path_when_checkout_metadata_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut git = thegn_core::util::git_cmd(dir.path());
        let output = git.args(["init", "-q"]).output().unwrap();
        assert!(output.status.success());

        let db = Db::open_memory().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        db.put_workspace(&root, "repo", "repo").unwrap();
        let project = db.create_project("sample", 0).unwrap();
        db.assign_workspace_project(&root, Some(project)).unwrap();

        std::fs::remove_dir_all(dir.path().join(".git")).unwrap();
        let resolved = unassign_root_arg(Some(root.clone())).unwrap();
        assert_eq!(resolved, dir.path());
        db.assign_workspace_project(&resolved.to_string_lossy(), None)
            .unwrap();
        assert!(db.project_of_workspace(&root).unwrap().is_none());
    }

    #[test]
    fn assign_unknown_program_leaves_workspace_state_untouched() {
        let db = Db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();

        let unregistered = dir.path().join("fresh-checkout");
        let error = assign_to_program(&db, &unregistered, "missing").unwrap_err();
        assert!(error.to_string().contains("no program named"));
        assert!(
            db.workspaces().unwrap().is_empty(),
            "failed assignment must not register the checkout"
        );

        let program = db.create_project("existing", 1).unwrap();
        let existing = dir.path().join("existing-checkout");
        let existing_s = existing.to_string_lossy().to_string();
        db.put_workspace(&existing_s, "kept-name", "repo").unwrap();
        db.assign_workspace_project(&existing_s, Some(program))
            .unwrap();
        let before_workspaces = db.workspaces().unwrap();
        let before_members = db.project_members(program).unwrap();
        let before_project = db.project_of_workspace(&existing_s).unwrap();

        let error = assign_to_program(&db, &existing, "missing").unwrap_err();
        assert!(error.to_string().contains("no program named"));

        let after_workspaces = db.workspaces().unwrap();
        assert_eq!(after_workspaces.len(), 1);
        assert_eq!(
            after_workspaces[0].repo_path,
            before_workspaces[0].repo_path
        );
        assert_eq!(after_workspaces[0].name, "kept-name");
        assert_eq!(
            after_workspaces[0].created_at,
            before_workspaces[0].created_at
        );
        assert_eq!(
            after_workspaces[0].last_active,
            before_workspaces[0].last_active
        );
        assert_eq!(after_workspaces[0].kind, before_workspaces[0].kind);
        assert_eq!(db.project_members(program).unwrap(), before_members);
        assert_eq!(
            db.project_of_workspace(&existing_s).unwrap(),
            before_project
        );
    }
}
