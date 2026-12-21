//! `thegn zone <action>` — manage zones: named groups of workspaces inside a
//! profile providing a soft, concurrent firewall (credential sub-vault + egress/
//! budget ceilings). Membership is DB-tracked (never path-inferred); policy is
//! in config (`[zone.<name>]`). See [`thegn_core::zone`].

use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::store::{ZoneDeleteOutcome, ZoneStore};
use thegn_core::{outln, repo, util};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List zones and their member counts.
    List,
    /// Create a zone.
    Create { name: String },
    /// Rename a zone.
    Rename { name: String, new_name: String },
    /// Delete a zone (refuses if it has members unless `--force`).
    Rm {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Assign a repo/workspace to a zone (use `none` to unassign).
    Assign {
        /// Zone name, or `none`/`-` to unassign.
        zone: String,
        /// Repo path (defaults to the current directory's repo root).
        repo: Option<String>,
    },
}

pub fn run(_cfg: &Config, action: Action) -> Result<()> {
    let db = Db::open()?;
    match action {
        Action::List => {
            let zones = db.list_zones()?;
            if zones.is_empty() {
                outln!("(no zones)");
            }
            for z in zones {
                outln!("{}  ({} member(s))", z.name, z.member_count);
            }
        }
        Action::Create { name } => {
            validate_zone_name(&name)?;
            db.create_zone(&name, util::now())?;
            outln!("created zone {name}");
        }
        Action::Rename { name, new_name } => {
            validate_zone_name(&new_name)?;
            db.rename_zone_by_name(&name, &new_name)?;
            outln!("renamed {name} → {new_name}");
        }
        Action::Rm { name, force } => match db.delete_zone_by_name(&name, force)? {
            ZoneDeleteOutcome::Deleted => outln!("deleted zone {name}"),
            ZoneDeleteOutcome::RefusedNonEmpty(n) => {
                bail!("zone {name} still has {n} member(s); reassign them or pass --force")
            }
        },
        Action::Assign { repo, zone } => {
            let root = repo_root_arg(repo)?;
            if is_unassign(&zone) {
                assign(&db, &root, None, None)?;
                outln!("unassigned {} from its zone", root.display());
            } else {
                let home = crate::zone_ui::home_dir();
                assign(&db, &root, Some(&zone), home.as_deref())?;
                outln!("assigned {} → zone {zone}", root.display());
            }
        }
    }
    Ok(())
}

/// `zone assign none` / `zone assign -` mean "unassign".
fn is_unassign(zone: &str) -> bool {
    zone.eq_ignore_ascii_case("none") || zone == "-"
}

/// Refuse names `zone assign` could never select: empty ones, and the
/// spellings it reads as "unassign".
fn validate_zone_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("zone name must not be empty");
    }
    if is_unassign(name) {
        bail!("zone name {name:?} is reserved: `zone assign {name}` means unassign");
    }
    Ok(())
}

/// The home directory cannot join a zone (the same rule as the zone picker's
/// `zone_ui::target_for`), even when it is a git repo. Unassigning it stays
/// allowed so an earlier assignment can be cleared.
fn refuse_home(root: &Path, home: Option<&Path>) -> Result<()> {
    let Some(home) = home else {
        return Ok(());
    };
    // An unresolvable `$HOME` can only match by its literal spelling.
    let canonical_matches = home.canonicalize().is_ok_and(|canonical| canonical == root);
    if root == home || canonical_matches {
        bail!("the home directory cannot join a zone: {}", root.display());
    }
    Ok(())
}

/// Assign `root`'s workspace to `zone` (or unassign with `None`). Assigning
/// refuses the home directory before touching the database; the zone lookup
/// and the write share one transaction (see `zone_ui::write_assignment`), and
/// an existing workspace row keeps its name.
fn assign(db: &Db, root: &Path, zone: Option<&str>, home: Option<&Path>) -> Result<()> {
    if let Some(zone) = zone {
        refuse_home(root, home)?;
        find_zone(db, zone)?;
    }
    let root_s = root.to_string_lossy();
    crate::zone_ui::write_assignment(db, &root_s, &repo::repo_name(root), zone)
        .map_err(anyhow::Error::msg)
}

fn find_zone(db: &Db, name: &str) -> Result<i64> {
    db.list_zones()?
        .into_iter()
        .find(|z| z.name == name)
        .map(|z| z.zone_id)
        .ok_or_else(|| {
            anyhow::anyhow!("no zone named {name:?} (create it with `zone create {name}`)")
        })
}

/// The main worktree of the repo at `path` (default: the current directory).
/// A path that is not inside a git repo is refused rather than registered as
/// a workspace.
fn repo_root_arg(path: Option<String>) -> Result<PathBuf> {
    let start = match path {
        Some(path) => PathBuf::from(path),
        None => std::env::current_dir()?,
    };
    match repo::main_worktree(&start) {
        Some(root) => Ok(root),
        None => bail!("not a git repo: {}", start.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    #[test]
    fn assign_refuses_a_path_outside_any_repo() {
        let dir = tempfile::tempdir().unwrap();
        let error = repo_root_arg(Some(dir.path().display().to_string()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a git repo"), "{error}");
    }

    #[test]
    fn reserved_and_empty_zone_names_are_refused() {
        for name in ["none", "None", "-", "", "  "] {
            assert!(validate_zone_name(name).is_err(), "{name:?}");
        }
        assert!(validate_zone_name("clientA").is_ok());
    }

    #[test]
    fn assign_keeps_an_existing_workspace_name() {
        let db = Db::open_memory().unwrap();
        db.create_zone("z1", 1).unwrap();
        db.put_workspace("/w/r", "Custom", "repo").unwrap();
        assign(&db, Path::new("/w/r"), Some("z1"), None).unwrap();
        let row = db
            .workspaces()
            .unwrap()
            .into_iter()
            .find(|row| row.repo_path == "/w/r")
            .unwrap();
        assert_eq!(row.name, "Custom");
        assert_eq!(db.zone_of_workspace("/w/r").unwrap().unwrap().name, "z1");

        assign(&db, Path::new("/w/r"), None, None).unwrap();
        assert!(db.zone_of_workspace("/w/r").unwrap().is_none());
    }

    #[test]
    fn assigning_the_home_repository_is_refused_and_unassignment_clears_membership() {
        let state = crate::testenv::IsolatedState::new();
        let home = state.root();
        let init = util::git_cmd(home)
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        let home_arg = home.to_string_lossy().into_owned();
        let repo_root = repo::main_worktree(home).expect("home git repository");
        let repo_key = repo_root.to_string_lossy().into_owned();
        let db = Db::open().unwrap();
        db.create_zone("z1", 1).unwrap();
        drop(db);

        let error = run(
            &Config::default(),
            Action::Assign {
                zone: "z1".into(),
                repo: Some(home_arg.clone()),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("home directory cannot join a zone"),
            "{error}"
        );
        let db = Db::open().unwrap();
        assert!(db.zone_of_workspace(&home_arg).unwrap().is_none());
        assert!(db.zone_of_workspace(&repo_key).unwrap().is_none());
        assert!(db.workspaces().unwrap().is_empty());
        db.put_workspace(&repo_key, "home", "repo").unwrap();
        let zone_id = db
            .list_zones()
            .unwrap()
            .into_iter()
            .find(|zone| zone.name == "z1")
            .expect("zone row")
            .zone_id;
        db.assign_workspace_zone(&repo_key, Some(zone_id)).unwrap();
        drop(db);

        run(
            &Config::default(),
            Action::Assign {
                zone: "none".into(),
                repo: Some(home_arg.clone()),
            },
        )
        .unwrap();
        let db = Db::open().unwrap();
        assert!(db.zone_of_workspace(&repo_key).unwrap().is_none());
    }

    #[test]
    fn assigning_the_home_repository_through_a_different_spelling_is_refused() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        let home = temp.real_path();
        let init = util::git_cmd(home)
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        let home_arg = home.to_string_lossy().into_owned();
        let db = Db::open_memory().unwrap();
        db.create_zone("z1", 1).unwrap();
        let error = assign(&db, home, Some("z1"), Some(temp.path()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("home directory cannot join a zone"),
            "{error}"
        );
        assert!(db.zone_of_workspace(&home_arg).unwrap().is_none());
        assert!(
            db.workspaces()
                .unwrap()
                .iter()
                .all(|row| row.repo_path.as_str() != home_arg.as_str())
        );
    }

    #[test]
    fn assign_to_a_missing_zone_names_it() {
        let db = Db::open_memory().unwrap();
        let error = assign(&db, Path::new("/w/r"), Some("nope"), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no zone named \"nope\""), "{error}");
    }
}
