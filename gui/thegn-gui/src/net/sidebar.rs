//! Sidebar commands: creating, removing, filing and reordering worktrees and
//! projects.
//!
//! Each command is one request to a catalog row of the daemon
//! ([`SidebarCmd::request`]): `worktrees.create` / `folders.assign` as before,
//! and `worktrees.remove`, `worktrees.rename`, `sidebar.reorder`,
//! `workspaces.add` and `workspaces.remove`. Two commands have no row and are
//! refused with the reason: pinning (a per-seat client preference the TUI keeps
//! in its own client-preferences file, not daemon state) and renaming a folder or
//! a project. Against a daemon that does not advertise `sidebar.v1` the app
//! refuses the commands that need it up front ([`SidebarCmd::needs_sidebar_v1`]).

use serde_json::{Value, json};

use crate::sidebar_state::MovePlan;

/// What a rename is aimed at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameTarget {
    /// A worktree, by path.
    Worktree(String),
    /// A folder.
    Folder {
        /// Its project.
        repo_root: String,
        /// Its current name.
        name: String,
    },
    /// A project, by root.
    Project(String),
}

/// One sidebar request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarCmd {
    /// `worktrees.create`: a worktree on a new branch.
    CreateWorktree {
        /// The project to create it in.
        repo_root: String,
        /// The new branch (also names the worktree).
        branch: String,
        /// Branch off this instead of the repository default (`sidebar.v1`).
        base: Option<String>,
        /// A configured worktree template to scaffold from (`sidebar.v1`).
        template: Option<String>,
    },
    /// `folders.assign`: file a worktree in a folder, or unfile it.
    AssignFolder {
        /// The worktree.
        worktree: String,
        /// The folder (created when new), or `None` to unfile.
        folder: Option<String>,
    },
    /// `worktrees.remove`: close a worktree, optionally deleting its files.
    RemoveWorktree {
        /// The worktree.
        path: String,
        /// Delete the checkout from disk too.
        delete_files: bool,
    },
    /// `worktrees.rename`: rename a worktree, folder or project.
    Rename {
        /// What.
        target: RenameTarget,
        /// The new name.
        to: String,
    },
    /// Pin to (or unpin from) the top of the project. Only the `--demo` daemon
    /// serves it: live pins are seat preferences
    /// (`ClientConfig::pinned_worktrees`).
    Pin {
        /// The worktree.
        path: String,
        /// Pinned or not.
        on: bool,
    },
    /// `sidebar.reorder`: move a worktree within or between runs.
    Move(MovePlan),
    /// `workspaces.add`: register a project.
    AddProject {
        /// Its directory.
        path: String,
    },
    /// `workspaces.remove`: forget a project (its files stay).
    RemoveProject {
        /// Its root.
        root: String,
    },
}

/// A request and the dialog waiting for its answer (`0`: none is).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarOp {
    /// Correlates [`NetEvent::SidebarResult`](super::NetEvent).
    pub id: u64,
    /// The request.
    pub cmd: SidebarCmd,
}

impl SidebarCmd {
    /// The catalog verb the request is.
    pub fn verb(&self) -> &'static str {
        match self {
            Self::CreateWorktree { .. } => "worktrees.create",
            Self::AssignFolder { .. } => "folders.assign",
            Self::RemoveWorktree { .. } => "worktrees.remove",
            Self::Rename { .. } => "worktrees.rename",
            Self::Pin { .. } => "sidebar.pin",
            Self::Move(_) => "sidebar.reorder",
            Self::AddProject { .. } => "workspaces.add",
            Self::RemoveProject { .. } => "workspaces.remove",
        }
    }

    /// Whether the daemon must advertise `sidebar.v1` for the request.
    pub fn needs_sidebar_v1(&self) -> bool {
        match self {
            Self::CreateWorktree { base, template, .. } => base.is_some() || template.is_some(),
            Self::AssignFolder { .. } => false,
            _ => true,
        }
    }

    /// The route and JSON body of the request, or why no daemon row can take it.
    pub fn request(&self) -> Result<(&'static str, Value), String> {
        Ok(match self {
            Self::CreateWorktree { repo_root, branch, base, template } => {
                let mut body = json!({"repo": repo_root, "branch": branch});
                if let Some(base) = base {
                    body["base"] = json!(base);
                }
                if let Some(template) = template {
                    body["template"] = json!(template);
                }
                ("/v1/worktrees", body)
            }
            Self::AssignFolder { worktree, folder: Some(f) } => ("/v1/worktrees/folder", json!({"worktree": worktree, "folder": f})),
            // Clearing is explicit, never an absent folder.
            Self::AssignFolder { worktree, folder: None } => ("/v1/worktrees/folder", json!({"worktree": worktree, "clear": true})),
            Self::RemoveWorktree { path, delete_files } => ("/v1/worktrees/remove", json!({"worktree": path, "delete_files": delete_files})),
            Self::Rename { target: RenameTarget::Worktree(path), to } => ("/v1/worktrees/rename", json!({"worktree": path, "to": to})),
            Self::Rename { .. } => return Err("the catalog has no row to rename a folder or a project (folders.rename, workspaces.rename)".into()),
            Self::Pin { .. } => return Err("pins are a per-seat client preference, not daemon state: there is no sidebar.pin row".into()),
            Self::Move(m) => ("/v1/sidebar/reorder", json!({"kind": "worktree", "worktree": m.path, "before": m.before, "folder": m.folder})),
            Self::AddProject { path } => ("/v1/workspaces", json!({"path": path})),
            Self::RemoveProject { root } => ("/v1/workspaces/remove", json!({"repo": root})),
        })
    }

    /// What succeeded, for the status line.
    pub fn done_label(&self) -> String {
        let last = |p: &str| {
            p.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(p)
                .to_string()
        };
        match self {
            Self::CreateWorktree { branch, .. } => format!("created worktree {branch}"),
            Self::AssignFolder {
                worktree,
                folder: Some(f),
            } => format!("filed {} in {f}", last(worktree)),
            Self::AssignFolder {
                worktree,
                folder: None,
            } => format!("unfiled {}", last(worktree)),
            Self::RemoveWorktree {
                path,
                delete_files: true,
            } => format!("deleted worktree {}", last(path)),
            Self::RemoveWorktree {
                path,
                delete_files: false,
            } => format!("closed worktree {}", last(path)),
            Self::Rename { to, .. } => format!("renamed to {to}"),
            Self::Pin { path, on: true } => format!("pinned {}", last(path)),
            Self::Pin { path, on: false } => format!("unpinned {}", last(path)),
            Self::Move(m) => format!("moved {}", last(&m.path)),
            Self::AddProject { path } => format!("added project {}", last(path)),
            Self::RemoveProject { root } => format!("removed project {}", last(root)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_verbs_the_daemon_has_go_without_the_feature() {
        let plain = SidebarCmd::CreateWorktree {
            repo_root: "/r".into(),
            branch: "b".into(),
            base: None,
            template: None,
        };
        let based = SidebarCmd::CreateWorktree {
            repo_root: "/r".into(),
            branch: "b".into(),
            base: Some("dev".into()),
            template: None,
        };
        assert!(!plain.needs_sidebar_v1() && based.needs_sidebar_v1());
        assert!(
            !SidebarCmd::AssignFolder {
                worktree: "/w".into(),
                folder: None
            }
            .needs_sidebar_v1()
        );
        for c in [
            SidebarCmd::RemoveWorktree {
                path: "/w".into(),
                delete_files: false,
            },
            SidebarCmd::Pin {
                path: "/w".into(),
                on: true,
            },
            SidebarCmd::AddProject { path: "/p".into() },
            SidebarCmd::RemoveProject { root: "/p".into() },
        ] {
            assert!(c.needs_sidebar_v1(), "{}", c.verb());
        }
    }

    #[test]
    fn creating_carries_a_base_and_a_template_only_when_given() {
        let plain = SidebarCmd::CreateWorktree {
            repo_root: "/r".into(),
            branch: "tg/x".into(),
            base: None,
            template: None,
        };
        assert_eq!(
            plain.request(),
            Ok(("/v1/worktrees", json!({"repo": "/r", "branch": "tg/x"})))
        );
        assert_eq!(plain.verb(), "worktrees.create");
        let full = SidebarCmd::CreateWorktree {
            repo_root: "/r".into(),
            branch: "x".into(),
            base: Some("dev".into()),
            template: Some("hotfix".into()),
        };
        assert_eq!(
            full.request(),
            Ok((
                "/v1/worktrees",
                json!({"repo": "/r", "branch": "x", "base": "dev", "template": "hotfix"})
            ))
        );
    }

    #[test]
    fn filing_and_unfiling_are_explicit() {
        let file = SidebarCmd::AssignFolder {
            worktree: "/w".into(),
            folder: Some("wip".into()),
        };
        assert_eq!(
            file.request(),
            Ok((
                "/v1/worktrees/folder",
                json!({"worktree": "/w", "folder": "wip"})
            ))
        );
        let unfile = SidebarCmd::AssignFolder {
            worktree: "/w".into(),
            folder: None,
        };
        assert_eq!(
            unfile.request(),
            Ok((
                "/v1/worktrees/folder",
                json!({"worktree": "/w", "clear": true})
            )),
            "clearing is explicit, never an absent folder"
        );
    }

    #[test]
    fn every_other_command_goes_to_its_catalog_row_or_is_refused_with_a_reason() {
        let m = MovePlan {
            path: "/r/x".into(),
            repo_root: "/r".into(),
            before: Some("/r/y".into()),
            folder: None,
        };
        let routed = [
            (
                SidebarCmd::RemoveWorktree {
                    path: "/r/x".into(),
                    delete_files: true,
                },
                "/v1/worktrees/remove",
                "worktrees.remove",
            ),
            (
                SidebarCmd::Rename {
                    target: RenameTarget::Worktree("/r/x".into()),
                    to: "b".into(),
                },
                "/v1/worktrees/rename",
                "worktrees.rename",
            ),
            (
                SidebarCmd::Move(m),
                "/v1/sidebar/reorder",
                "sidebar.reorder",
            ),
            (
                SidebarCmd::AddProject {
                    path: "/p/app".into(),
                },
                "/v1/workspaces",
                "workspaces.add",
            ),
            (
                SidebarCmd::RemoveProject {
                    root: "/p/app".into(),
                },
                "/v1/workspaces/remove",
                "workspaces.remove",
            ),
        ];
        for (cmd, route, verb) in &routed {
            let (path, _) = cmd.request().unwrap_or_else(|e| panic!("{verb}: {e}"));
            assert_eq!((path, cmd.verb()), (*route, *verb));
        }
        let moved = routed[2].0.request().unwrap().1;
        assert_eq!(
            moved,
            json!({"kind": "worktree", "worktree": "/r/x", "before": "/r/y", "folder": null})
        );
        let removed = routed[0].0.request().unwrap().1;
        assert_eq!(removed, json!({"worktree": "/r/x", "delete_files": true}));
        for refused in [
            SidebarCmd::Pin {
                path: "/r/x".into(),
                on: true,
            },
            SidebarCmd::Rename {
                target: RenameTarget::Folder {
                    repo_root: "/r".into(),
                    name: "a".into(),
                },
                to: "b".into(),
            },
            SidebarCmd::Rename {
                target: RenameTarget::Project("/r".into()),
                to: "b".into(),
            },
        ] {
            assert!(refused.request().is_err(), "{}", refused.verb());
        }
    }

    #[test]
    fn every_command_has_a_done_line() {
        let cmds = [
            SidebarCmd::RemoveWorktree {
                path: "/r/x".into(),
                delete_files: true,
            },
            SidebarCmd::Pin {
                path: "/r/x".into(),
                on: false,
            },
            SidebarCmd::AddProject {
                path: "/p/app".into(),
            },
        ];
        assert_eq!(cmds[0].done_label(), "deleted worktree x");
        assert_eq!(cmds[1].done_label(), "unpinned x");
        assert_eq!(cmds[2].done_label(), "added project app");
    }
}
