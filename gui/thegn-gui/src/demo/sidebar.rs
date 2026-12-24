//! The demo daemon's sidebar: the badges, folders and templates it publishes
//! as the `sidebar` topic, and the sidebar verbs applied to local state.
//!
//! It behaves like a daemon that advertises `sidebar.v1`: every verb works,
//! refuses what a real one would (removing `home`, an existing branch, an
//! unknown worktree), and republishes both topics a verb touches.

use thegn_proto::control_dto::WorktreeInfo;

use super::{HOME, worktrees};
use crate::net::{RenameTarget, SidebarCmd};
use crate::sidebar_state::{
    CiState, FolderInfo, MovePlan, PrBadge, PrState, SidebarDetail, Tier, WorktreeDetail,
};

/// The demo's sidebar detail: a mix of every badge the rows can show.
pub fn detail() -> SidebarDetail {
    fn d(dir: &str, f: impl FnOnce(&mut WorktreeDetail)) -> WorktreeDetail {
        let mut w = WorktreeDetail {
            path: format!("{HOME}/{dir}"),
            ..WorktreeDetail::default()
        };
        f(&mut w);
        w
    }
    fn pr(number: u64, state: PrState) -> Option<PrBadge> {
        Some(PrBadge { number, state })
    }
    SidebarDetail {
        worktrees: vec![
            d("thegn/main", |w| {
                w.behind = 3;
                w.ci = Some(CiState::Pass);
            }),
            d("thegn/merry-stream", |w| {
                w.dirty = 4;
                w.ahead = 2;
                w.pr = pr(2171, PrState::Draft);
                w.ci = Some(CiState::Running);
                w.tier = Tier::Working;
                w.pinned = true;
            }),
            d("thegn/quiet-river", |w| {
                w.ahead = 1;
                w.pr = pr(2102, PrState::Open);
                w.ci = Some(CiState::Fail);
                w.tier = Tier::Failure;
                w.folder = Some("agents".into());
            }),
            d("muse/main", |w| w.ci = Some(CiState::Pass)),
            d("muse/agent-session", |w| {
                w.dirty = 1;
                w.pr = pr(88, PrState::Open);
                w.ci = Some(CiState::Pass);
                w.tier = Tier::Ready;
            }),
        ],
        folders: vec![FolderInfo {
            repo_root: format!("{HOME}/thegn"),
            name: "agents".into(),
        }],
        templates: vec!["rust-crate".into(), "agent-task".into()],
    }
}

/// The demo daemon's worktrees and sidebar detail.
pub struct State {
    /// `worktrees.list`.
    pub worktrees: Vec<WorktreeInfo>,
    /// The `sidebar` topic.
    pub detail: SidebarDetail,
}

impl State {
    /// The initial state.
    pub fn new() -> Self {
        Self {
            worktrees: worktrees(),
            detail: detail(),
        }
    }

    fn info(&self, path: &str) -> Option<&WorktreeInfo> {
        self.worktrees.iter().find(|w| w.path == path)
    }

    /// The detail row of `path`, created when it has none yet.
    fn detail_mut(&mut self, path: &str) -> &mut WorktreeDetail {
        let at = match self.detail.worktrees.iter().position(|d| d.path == path) {
            Some(i) => i,
            None => {
                self.detail.worktrees.push(WorktreeDetail {
                    path: path.to_string(),
                    ..WorktreeDetail::default()
                });
                self.detail.worktrees.len() - 1
            }
        };
        &mut self.detail.worktrees[at]
    }

    fn ensure_folder(&mut self, repo_root: &str, name: &str) {
        if !self
            .detail
            .folders
            .iter()
            .any(|f| f.repo_root == repo_root && f.name == name)
        {
            self.detail.folders.push(FolderInfo {
                repo_root: repo_root.to_string(),
                name: name.to_string(),
            });
        }
    }

    /// Apply `cmd`; the created worktree's path, or why it was refused.
    pub fn apply(&mut self, cmd: &SidebarCmd) -> Result<Option<String>, String> {
        match cmd {
            SidebarCmd::CreateWorktree {
                repo_root,
                branch,
                template,
                ..
            } => {
                let branch = branch.trim();
                if branch.is_empty() {
                    return Err("a branch name is required".into());
                }
                if self
                    .worktrees
                    .iter()
                    .any(|w| &w.repo_root == repo_root && w.branch == branch)
                {
                    return Err(format!("branch {branch} already has a worktree"));
                }
                let path = format!("{repo_root}/{}", branch.replace('/', "-"));
                self.worktrees.push(WorktreeInfo {
                    id: String::new(),
                    path: path.clone(),
                    branch: branch.to_string(),
                    repo_root: repo_root.clone(),
                    location: String::new(),
                    created_at: 1_760_500_000,
                });
                if template.is_some() {
                    self.detail_mut(&path).tier = Tier::Working;
                }
                Ok(Some(path))
            }
            SidebarCmd::AssignFolder { worktree, folder } => {
                let root = self
                    .info(worktree)
                    .map(|w| w.repo_root.clone())
                    .ok_or("no such worktree")?;
                if let Some(f) = folder {
                    self.ensure_folder(&root, f);
                }
                self.detail_mut(worktree).folder = folder.clone();
                Ok(None)
            }
            SidebarCmd::RemoveWorktree { path, .. } => {
                let w = self.info(path).ok_or("no such worktree")?;
                if w.branch == "main" || w.branch == "master" {
                    return Err("the home worktree cannot be removed".into());
                }
                self.worktrees.retain(|w| &w.path != path);
                self.detail.worktrees.retain(|d| &d.path != path);
                Ok(None)
            }
            SidebarCmd::Rename { target, to } => {
                let to = to.trim();
                if to.is_empty() {
                    return Err("a name is required".into());
                }
                match target {
                    RenameTarget::Worktree(path) => {
                        let w = self
                            .worktrees
                            .iter_mut()
                            .find(|w| &w.path == path)
                            .ok_or("no such worktree")?;
                        w.branch = to.to_string();
                    }
                    RenameTarget::Folder { repo_root, name } => {
                        for f in self
                            .detail
                            .folders
                            .iter_mut()
                            .filter(|f| &f.repo_root == repo_root && &f.name == name)
                        {
                            f.name = to.to_string();
                        }
                        for d in self
                            .detail
                            .worktrees
                            .iter_mut()
                            .filter(|d| d.folder.as_deref() == Some(name.as_str()))
                        {
                            d.folder = Some(to.to_string());
                        }
                    }
                    RenameTarget::Project(_) => {
                        return Err("projects cannot be renamed in the demo".into());
                    }
                }
                Ok(None)
            }
            SidebarCmd::Pin { path, on } => {
                self.info(path).ok_or("no such worktree")?;
                self.detail_mut(path).pinned = *on;
                Ok(None)
            }
            SidebarCmd::Move(plan) => {
                self.info(&plan.path).ok_or("no such worktree")?;
                self.apply_move(plan);
                Ok(None)
            }
            SidebarCmd::AddProject { path } => {
                let root = path.trim_end_matches('/').to_string();
                if root.is_empty() {
                    return Err("a directory is required".into());
                }
                if self.worktrees.iter().any(|w| w.repo_root == root) {
                    return Err("that project is already open".into());
                }
                self.worktrees.push(WorktreeInfo {
                    id: String::new(),
                    path: format!("{root}/main"),
                    branch: "main".into(),
                    repo_root: root,
                    location: String::new(),
                    created_at: 1_760_500_000,
                });
                Ok(None)
            }
            SidebarCmd::RemoveProject { root } => {
                if !self.worktrees.iter().any(|w| &w.repo_root == root) {
                    return Err("no such project".into());
                }
                self.worktrees.retain(|w| &w.repo_root != root);
                let live: Vec<String> = self.worktrees.iter().map(|w| w.path.clone()).collect();
                self.detail.worktrees.retain(|d| live.contains(&d.path));
                self.detail.folders.retain(|f| &f.repo_root != root);
                Ok(None)
            }
        }
    }

    /// Reorder the detail so the worktree lands where `plan` says. The detail
    /// is the manual order: every worktree of the project is listed first, so
    /// "before X" and "the end of the run" mean the same thing everywhere.
    fn apply_move(&mut self, plan: &MovePlan) {
        let siblings: Vec<String> = self
            .worktrees
            .iter()
            .filter(|w| w.repo_root == plan.repo_root)
            .map(|w| w.path.clone())
            .collect();
        for p in &siblings {
            self.detail_mut(p);
        }
        if let Some(f) = &plan.folder {
            self.ensure_folder(&plan.repo_root, f);
        }
        let Some(from) = self
            .detail
            .worktrees
            .iter()
            .position(|d| d.path == plan.path)
        else {
            return;
        };
        let mut moved = self.detail.worktrees.remove(from);
        moved.folder = plan.folder.clone();
        let in_project = |d: &WorktreeDetail| siblings.contains(&d.path);
        let at = plan
            .before
            .as_ref()
            .and_then(|b| self.detail.worktrees.iter().position(|d| &d.path == b))
            .or_else(|| {
                self.detail
                    .worktrees
                    .iter()
                    .rposition(|d| in_project(d) && d.folder == plan.folder)
                    .map(|i| i + 1)
            })
            .or_else(|| {
                self.detail
                    .worktrees
                    .iter()
                    .rposition(in_project)
                    .map(|i| i + 1)
            })
            .unwrap_or(self.detail.worktrees.len());
        self.detail.worktrees.insert(at, moved);
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RowKey, SidebarOpts, SidebarRow, build_sidebar_with};
    use std::collections::{HashMap, HashSet};

    fn rows(s: &State) -> Vec<SidebarRow> {
        let none = HashSet::new();
        build_sidebar_with(
            &s.worktrees,
            &[],
            &HashMap::new(),
            SidebarOpts {
                collapsed: &none,
                detail: Some(&s.detail),
                filter: "",
                pins: &[],
            },
        )
    }

    /// The `thegn` project's worktrees and folders, top to bottom.
    fn order(s: &State) -> Vec<String> {
        let mut inside = false;
        let mut out = Vec::new();
        for r in rows(s) {
            match r.key {
                RowKey::Repo(root) => inside = root == format!("{HOME}/thegn"),
                RowKey::Worktree(p) if inside => {
                    out.push(p.rsplit('/').next().unwrap_or(&p).to_string())
                }
                RowKey::Folder(_, n) if inside => out.push(format!("[{n}]")),
                _ => {}
            }
        }
        out
    }

    fn thegn(dir: &str) -> String {
        format!("{HOME}/thegn/{dir}")
    }

    #[test]
    fn the_demo_detail_covers_every_worktree_and_pins_the_working_one() {
        let s = State::new();
        assert_eq!(
            order(&s),
            ["main", "merry-stream", "[agents]", "quiet-river"]
        );
        for w in &s.worktrees {
            assert!(s.detail.get(&w.path).is_some(), "{}", w.path);
        }
    }

    #[test]
    fn creating_a_worktree_refuses_a_taken_branch_and_lists_the_new_one() {
        let mut s = State::new();
        let root = format!("{HOME}/thegn");
        let make = |b: &str| SidebarCmd::CreateWorktree {
            repo_root: root.clone(),
            branch: b.into(),
            base: None,
            template: None,
        };
        assert_eq!(s.apply(&make("tg/new-one")), Ok(Some(thegn("tg-new-one"))));
        assert!(
            s.apply(&make("tg/new-one"))
                .unwrap_err()
                .contains("already")
        );
        assert!(s.apply(&make("  ")).is_err());
        assert!(order(&s).contains(&"tg-new-one".to_string()));
    }

    #[test]
    fn filing_pinning_and_removing_change_the_rows_and_home_cannot_be_removed() {
        let mut s = State::new();
        s.apply(&SidebarCmd::AssignFolder {
            worktree: thegn("merry-stream"),
            folder: Some("wip".into()),
        })
        .unwrap();
        assert_eq!(
            order(&s),
            ["main", "[agents]", "quiet-river", "[wip]", "merry-stream"]
        );
        s.apply(&SidebarCmd::AssignFolder {
            worktree: thegn("merry-stream"),
            folder: None,
        })
        .unwrap();
        s.apply(&SidebarCmd::Pin {
            path: thegn("quiet-river"),
            on: true,
        })
        .unwrap();
        s.apply(&SidebarCmd::Pin {
            path: thegn("merry-stream"),
            on: false,
        })
        .unwrap();
        assert_eq!(
            order(&s)[..4],
            ["main", "merry-stream", "[agents]", "quiet-river"],
            "quiet-river is filed, so its pin changes nothing visible"
        );
        let err = s
            .apply(&SidebarCmd::RemoveWorktree {
                path: thegn("main"),
                delete_files: false,
            })
            .unwrap_err();
        assert!(err.contains("home"));
        s.apply(&SidebarCmd::RemoveWorktree {
            path: thegn("quiet-river"),
            delete_files: false,
        })
        .unwrap();
        assert!(!order(&s).contains(&"quiet-river".to_string()));
        assert!(
            s.apply(&SidebarCmd::Pin {
                path: "/nowhere".into(),
                on: true
            })
            .is_err()
        );
    }

    #[test]
    fn a_move_lands_before_its_target_or_at_the_end_of_its_run() {
        let mut s = State::new();
        let root = format!("{HOME}/thegn");
        // Unfile quiet-river to the end of the loose list, ahead of nothing.
        s.apply(&SidebarCmd::Move(MovePlan {
            path: thegn("quiet-river"),
            repo_root: root.clone(),
            before: None,
            folder: None,
        }))
        .unwrap();
        assert_eq!(
            order(&s)[..4],
            ["main", "merry-stream", "quiet-river", "[agents]"]
        );
        // Then before merry-stream: pinned still outranks it, so only the manual order shows.
        s.apply(&SidebarCmd::Move(MovePlan {
            path: thegn("quiet-river"),
            repo_root: root,
            before: Some(thegn("merry-stream")),
            folder: None,
        }))
        .unwrap();
        let d: Vec<&str> = s
            .detail
            .worktrees
            .iter()
            .map(|d| d.path.rsplit('/').next().unwrap_or(""))
            .collect();
        let (q, m) = (
            d.iter().position(|p| *p == "quiet-river"),
            d.iter().position(|p| *p == "merry-stream"),
        );
        assert!(q < m, "{d:?}");
    }

    #[test]
    fn projects_are_added_and_removed_with_their_worktrees() {
        let mut s = State::new();
        s.apply(&SidebarCmd::AddProject {
            path: "/home/demo/code/new/".into(),
        })
        .unwrap();
        assert!(
            s.worktrees
                .iter()
                .any(|w| w.path == "/home/demo/code/new/main")
        );
        assert!(
            s.apply(&SidebarCmd::AddProject {
                path: "/home/demo/code/new".into()
            })
            .is_err()
        );
        s.apply(&SidebarCmd::RemoveProject {
            root: format!("{HOME}/muse"),
        })
        .unwrap();
        assert!(s.worktrees.iter().all(|w| !w.repo_root.ends_with("/muse")));
        assert!(
            s.detail
                .worktrees
                .iter()
                .all(|d| !d.path.contains("/muse/"))
        );
    }

    #[test]
    fn renames_follow_through_to_the_folder_members() {
        let mut s = State::new();
        let root = format!("{HOME}/thegn");
        s.apply(&SidebarCmd::Rename {
            target: RenameTarget::Folder {
                repo_root: root,
                name: "agents".into(),
            },
            to: "bots".into(),
        })
        .unwrap();
        assert!(order(&s).contains(&"[bots]".to_string()));
        assert_eq!(
            s.detail
                .get(&thegn("quiet-river"))
                .and_then(|d| d.folder.clone())
                .as_deref(),
            Some("bots")
        );
        s.apply(&SidebarCmd::Rename {
            target: RenameTarget::Worktree(thegn("quiet-river")),
            to: "tg/river".into(),
        })
        .unwrap();
        assert!(s.worktrees.iter().any(|w| w.branch == "tg/river"));
        assert!(
            s.apply(&SidebarCmd::Rename {
                target: RenameTarget::Project("x".into()),
                to: "y".into()
            })
            .is_err()
        );
    }
}
