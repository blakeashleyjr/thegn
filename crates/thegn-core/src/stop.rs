//! Pure ownership-based planning for stopping work started by thegn.
//!
//! This module deliberately has no process discovery or signalling code. Its
//! inputs are durable ownership records and a process snapshot gathered by the
//! host; a process is eligible only when its pid and start time match a record.

use std::path::PathBuf;

/// Stable identity for a process instance. `start_time` prevents a recycled pid
/// from being mistaken for the process recorded by thegn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_time: u64,
}

/// A process currently visible in the host's process table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSnapshot {
    pub identity: ProcessIdentity,
    pub process_group: u32,
    /// Exact owned systemd scope, when the host can read cgroup membership.
    pub scope: Option<String>,
}

/// The durable owner that authorizes a stop plan entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessOwner {
    Pane { pane_id: String },
    Dispatch { dispatch_id: i64 },
    Lane { lane_id: i64 },
    Job { job_id: String },
    Sandbox { sandbox_id: String },
}

/// A durable record associating a process instance and group with its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedProcess {
    pub owner: ProcessOwner,
    pub identity: ProcessIdentity,
    pub process_group: u32,
    pub scope: Option<String>,
    pub worktree: PathBuf,
}

/// A requested project or worktree boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopTarget {
    Project { root: PathBuf },
    Worktree { path: PathBuf },
}

/// Why a durable record is excluded from a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopRefusal {
    ProcessGone {
        owner: ProcessOwner,
        pid: u32,
    },
    StartTimeMismatch {
        owner: ProcessOwner,
        pid: u32,
    },
    ProtectedPid {
        owner: ProcessOwner,
        pid: u32,
    },
    InvalidProcessGroup {
        owner: ProcessOwner,
        process_group: u32,
    },
    CallerOrAncestor {
        owner: ProcessOwner,
        pid: u32,
    },
}

/// An authorized process group and its durable owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopEntry {
    pub owner: ProcessOwner,
    pub identity: ProcessIdentity,
    pub process_group: u32,
    pub scope: Option<String>,
    /// False when the recorded leader exited but its owned scope still has
    /// members. The scope may be stopped; the stale PID must not be signalled.
    pub leader_present: bool,
}

/// Registered worktree membership in a project. The worktree path may be
/// outside the repository directory (for example, a linked checkout).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectWorktree {
    pub project_root: PathBuf,
    pub worktree: PathBuf,
}

/// The output of the pure stop planner.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StopPlan {
    pub entries: Vec<StopEntry>,
    pub refusals: Vec<StopRefusal>,
}

/// Build a stop plan from durable ownership records and a process snapshot.
///
/// Worktree targets match the recorded worktree exactly. Project targets match
/// only registered worktree membership. No path or argv data from the process
/// snapshot participates in ownership decisions.
pub fn plan(
    target: &StopTarget,
    records: &[OwnedProcess],
    processes: &[ProcessSnapshot],
    caller_group: u32,
    caller_and_ancestors: &[u32],
    project_worktrees: &[ProjectWorktree],
) -> StopPlan {
    let mut result = StopPlan::default();
    for record in records {
        if !belongs_to_target(&record.worktree, target, project_worktrees) {
            continue;
        }
        if record.identity.pid == 1 {
            result.refusals.push(StopRefusal::ProtectedPid {
                owner: record.owner.clone(),
                pid: record.identity.pid,
            });
            continue;
        }
        if record.identity.pid == 0 || record.process_group == 0 {
            result.refusals.push(StopRefusal::InvalidProcessGroup {
                owner: record.owner.clone(),
                process_group: record.process_group,
            });
            continue;
        }
        if let Some(process) = processes.iter().find(|process| {
            (process.process_group == record.process_group
                || record
                    .scope
                    .as_ref()
                    .is_some_and(|scope| process.scope.as_ref() == Some(scope)))
                && process.identity.pid == 1
        }) {
            result.refusals.push(StopRefusal::ProtectedPid {
                owner: record.owner.clone(),
                pid: process.identity.pid,
            });
            continue;
        }
        if record.process_group == caller_group
            || caller_and_ancestors.contains(&record.identity.pid)
        {
            result.refusals.push(StopRefusal::CallerOrAncestor {
                owner: record.owner.clone(),
                pid: record.identity.pid,
            });
            continue;
        }
        let protected_member = processes.iter().find(|process| {
            (process.process_group == record.process_group
                || record
                    .scope
                    .as_ref()
                    .is_some_and(|scope| process.scope.as_ref() == Some(scope)))
                && caller_and_ancestors.contains(&process.identity.pid)
        });
        if let Some(process) = protected_member {
            result.refusals.push(StopRefusal::CallerOrAncestor {
                owner: record.owner.clone(),
                pid: process.identity.pid,
            });
            continue;
        }
        match processes
            .iter()
            .find(|process| process.identity.pid == record.identity.pid)
        {
            None if record.scope.as_ref().is_some_and(|scope| {
                processes
                    .iter()
                    .any(|process| process.scope.as_ref() == Some(scope))
            }) =>
            {
                result.entries.push(StopEntry {
                    owner: record.owner.clone(),
                    identity: record.identity,
                    process_group: record.process_group,
                    scope: record.scope.clone(),
                    leader_present: false,
                });
            }
            None => result.refusals.push(StopRefusal::ProcessGone {
                owner: record.owner.clone(),
                pid: record.identity.pid,
            }),
            Some(process) if process.identity.start_time != record.identity.start_time => {
                result.refusals.push(StopRefusal::StartTimeMismatch {
                    owner: record.owner.clone(),
                    pid: record.identity.pid,
                });
            }
            Some(process) if process.process_group != record.process_group => {
                result.refusals.push(StopRefusal::InvalidProcessGroup {
                    owner: record.owner.clone(),
                    process_group: record.process_group,
                });
            }
            Some(_) => result.entries.push(StopEntry {
                owner: record.owner.clone(),
                identity: record.identity,
                process_group: record.process_group,
                scope: record.scope.clone(),
                leader_present: true,
            }),
        }
    }
    result
}

fn belongs_to_target(
    worktree: &std::path::Path,
    target: &StopTarget,
    project_worktrees: &[ProjectWorktree],
) -> bool {
    match target {
        StopTarget::Worktree { path } => worktree == path,
        StopTarget::Project { root } => project_worktrees
            .iter()
            .any(|membership| membership.project_root == *root && membership.worktree == *worktree),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(pid: u32, start_time: u64, group: u32, worktree: &str) -> OwnedProcess {
        OwnedProcess {
            owner: ProcessOwner::Dispatch { dispatch_id: 7 },
            identity: ProcessIdentity { pid, start_time },
            process_group: group,
            scope: Some("thegn-test.scope".into()),
            worktree: PathBuf::from(worktree),
        }
    }

    fn process(pid: u32, start_time: u64, group: u32) -> ProcessSnapshot {
        ProcessSnapshot {
            identity: ProcessIdentity { pid, start_time },
            process_group: group,
            scope: Some("thegn-test.scope".into()),
        }
    }

    #[test]
    fn plan_includes_only_matching_recorded_processes_in_target() {
        let records = [
            record(41, 100, 41, "/projects/alpha/wt-a"),
            record(42, 101, 42, "/projects/beta/wt-b"),
        ];
        let processes = [process(41, 100, 41), process(99, 200, 99)];
        let project_worktrees = [ProjectWorktree {
            project_root: PathBuf::from("/projects/alpha"),
            worktree: PathBuf::from("/projects/alpha/wt-a"),
        }];

        let result = plan(
            &StopTarget::Project {
                root: PathBuf::from("/projects/alpha"),
            },
            &records,
            &processes,
            12,
            &[12, 2],
            &project_worktrees,
        );

        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].identity.pid, 41);
        assert!(result.refusals.is_empty());
    }

    #[test]
    fn recycled_pid_is_refused_by_start_time() {
        let result = plan(
            &StopTarget::Worktree {
                path: PathBuf::from("/projects/alpha/wt-a"),
            },
            &[record(41, 100, 41, "/projects/alpha/wt-a")],
            &[process(41, 101, 41)],
            12,
            &[],
            &[],
        );

        assert!(result.entries.is_empty());
        assert_eq!(
            result.refusals,
            [StopRefusal::StartTimeMismatch {
                owner: ProcessOwner::Dispatch { dispatch_id: 7 },
                pid: 41,
            }]
        );
    }

    #[test]
    fn caller_group_and_ancestor_pids_are_refused() {
        let records = [
            record(12, 1, 12, "/projects/alpha/wt-a"),
            record(41, 2, 41, "/projects/alpha/wt-a"),
        ];
        let result = plan(
            &StopTarget::Project {
                root: PathBuf::from("/projects/alpha"),
            },
            &records,
            &[process(12, 1, 12), process(41, 2, 41)],
            41,
            &[12],
            // Project membership comes from registered worktrees, not path prefixes.
            &[ProjectWorktree {
                project_root: PathBuf::from("/projects/alpha"),
                worktree: PathBuf::from("/projects/alpha/wt-a"),
            }],
        );

        assert!(result.entries.is_empty());
        assert_eq!(result.refusals.len(), 2);
    }

    #[test]
    fn pid_one_is_refused_even_when_a_record_matches() {
        let result = plan(
            &StopTarget::Worktree {
                path: PathBuf::from("/projects/alpha/wt-a"),
            },
            &[record(1, 1, 1, "/projects/alpha/wt-a")],
            &[process(1, 1, 1)],
            12,
            &[],
            &[],
        );

        assert!(result.entries.is_empty());
        assert_eq!(
            result.refusals,
            [StopRefusal::ProtectedPid {
                owner: ProcessOwner::Dispatch { dispatch_id: 7 },
                pid: 1,
            }]
        );
    }

    #[test]
    fn project_uses_registered_worktree_membership_not_path_prefixes() {
        let project = PathBuf::from("/projects/alpha");
        let external = PathBuf::from("/elsewhere/alpha-linked");
        let nested_other = PathBuf::from("/projects/alpha/other-project");
        let memberships = [
            ProjectWorktree {
                project_root: project.clone(),
                worktree: external.clone(),
            },
            ProjectWorktree {
                project_root: PathBuf::from("/projects/other"),
                worktree: nested_other.clone(),
            },
        ];
        let records = [
            record(41, 100, 41, "/elsewhere/alpha-linked"),
            record(42, 101, 42, "/projects/alpha/other-project"),
        ];
        let result = plan(
            &StopTarget::Project {
                root: project.clone(),
            },
            &records,
            &[process(41, 100, 41), process(42, 101, 42)],
            12,
            &[],
            &memberships,
        );

        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].identity.pid, 41);
        assert_eq!(result.entries[0].scope, Some("thegn-test.scope".into()));
    }

    #[test]
    fn protected_member_refuses_group_even_when_owner_is_not_protected() {
        let result = plan(
            &StopTarget::Worktree {
                path: PathBuf::from("/projects/alpha/wt-a"),
            },
            &[record(41, 100, 40, "/projects/alpha/wt-a")],
            &[process(41, 100, 40), process(12, 101, 40)],
            12,
            &[12],
            &[],
        );

        assert!(result.entries.is_empty());
        assert_eq!(
            result.refusals,
            [StopRefusal::CallerOrAncestor {
                owner: ProcessOwner::Dispatch { dispatch_id: 7 },
                pid: 12,
            }]
        );
    }

    #[test]
    fn scope_stop_refuses_ancestor_in_another_process_group() {
        let result = plan(
            &StopTarget::Worktree {
                path: PathBuf::from("/projects/alpha/wt-a"),
            },
            &[record(41, 100, 40, "/projects/alpha/wt-a")],
            &[process(41, 100, 40), process(12, 101, 80)],
            12,
            &[12],
            &[],
        );

        assert!(result.entries.is_empty());
        assert_eq!(
            result.refusals,
            [StopRefusal::CallerOrAncestor {
                owner: ProcessOwner::Dispatch { dispatch_id: 7 },
                pid: 12,
            }]
        );
    }

    #[test]
    fn departed_leader_retains_owned_scope_for_surviving_group() {
        let result = plan(
            &StopTarget::Worktree {
                path: PathBuf::from("/projects/alpha/wt-a"),
            },
            &[record(41, 100, 40, "/projects/alpha/wt-a")],
            &[process(42, 101, 40)],
            12,
            &[],
            &[],
        );

        assert_eq!(result.entries.len(), 1);
        assert!(!result.entries[0].leader_present);
        assert_eq!(result.entries[0].scope.as_deref(), Some("thegn-test.scope"));
    }

    #[test]
    fn departed_leader_without_verifiable_scope_is_reported_gone() {
        let mut survivor = process(42, 101, 40);
        survivor.scope = None;
        let result = plan(
            &StopTarget::Worktree {
                path: PathBuf::from("/projects/alpha/wt-a"),
            },
            &[record(41, 100, 40, "/projects/alpha/wt-a")],
            &[survivor],
            12,
            &[],
            &[],
        );

        assert!(result.entries.is_empty());
        assert_eq!(
            result.refusals,
            [StopRefusal::ProcessGone {
                owner: ProcessOwner::Dispatch { dispatch_id: 7 },
                pid: 41,
            }]
        );
    }
}
