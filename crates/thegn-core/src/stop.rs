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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessSnapshot {
    pub identity: ProcessIdentity,
    pub process_group: u32,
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
    ProcessGone { owner: ProcessOwner, pid: u32 },
    StartTimeMismatch { owner: ProcessOwner, pid: u32 },
    ProtectedPid { owner: ProcessOwner, pid: u32 },
    InvalidProcessGroup { owner: ProcessOwner, process_group: u32 },
    CallerOrAncestor { owner: ProcessOwner, pid: u32 },
}

/// An authorized process group and its durable owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopEntry {
    pub owner: ProcessOwner,
    pub identity: ProcessIdentity,
    pub process_group: u32,
    pub scope: Option<String>,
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
/// records rooted at or below the project directory. No path or argv data from
/// the process snapshot participates in ownership decisions.
pub fn plan(
    target: &StopTarget,
    records: &[OwnedProcess],
    processes: &[ProcessSnapshot],
    caller_group: u32,
    caller_and_ancestors: &[u32],
) -> StopPlan {
    let mut result = StopPlan::default();
    for record in records {
        if !belongs_to_target(&record.worktree, target) {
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
        if caller_and_ancestors.contains(&record.identity.pid)
            || record.process_group == caller_group
        {
            result.refusals.push(StopRefusal::CallerOrAncestor {
                owner: record.owner.clone(),
                pid: record.identity.pid,
            });
            continue;
        }
        match processes.iter().find(|process| process.identity.pid == record.identity.pid) {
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
            }),
        }
    }
    result
}

fn belongs_to_target(worktree: &std::path::Path, target: &StopTarget) -> bool {
    match target {
        StopTarget::Worktree { path } => worktree == path,
        StopTarget::Project { root } => worktree == root || worktree.starts_with(root),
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
        }
    }

    #[test]
    fn plan_includes_only_matching_recorded_processes_in_target() {
        let records = [
            record(41, 100, 41, "/projects/alpha/wt-a"),
            record(42, 101, 42, "/projects/beta/wt-b"),
        ];
        let processes = [process(41, 100, 41), process(99, 200, 99)];

        let result = plan(
            &StopTarget::Project { root: PathBuf::from("/projects/alpha") },
            &records,
            &processes,
            12,
            &[12, 2],
        );

        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].identity.pid, 41);
        assert!(result.refusals.is_empty());
    }

    #[test]
    fn recycled_pid_is_refused_by_start_time() {
        let result = plan(
            &StopTarget::Worktree { path: PathBuf::from("/projects/alpha/wt-a") },
            &[record(41, 100, 41, "/projects/alpha/wt-a")],
            &[process(41, 101, 41)],
            12,
            &[],
        );

        assert!(result.entries.is_empty());
        assert_eq!(result.refusals, [StopRefusal::StartTimeMismatch {
            owner: ProcessOwner::Dispatch { dispatch_id: 7 },
            pid: 41,
        }]);
    }

    #[test]
    fn caller_group_and_ancestor_pids_are_refused() {
        let records = [
            record(12, 1, 12, "/projects/alpha/wt-a"),
            record(41, 2, 41, "/projects/alpha/wt-a"),
        ];
        let result = plan(
            &StopTarget::Project { root: PathBuf::from("/projects/alpha") },
            &records,
            &[process(12, 1, 12), process(41, 2, 41)],
            41,
            &[12],
        );

        assert!(result.entries.is_empty());
        assert_eq!(result.refusals.len(), 2);
    }

    #[test]
    fn pid_one_is_refused_even_when_a_record_matches() {
        let result = plan(
            &StopTarget::Worktree { path: PathBuf::from("/projects/alpha/wt-a") },
            &[record(1, 1, 1, "/projects/alpha/wt-a")],
            &[process(1, 1, 1)],
            12,
            &[],
        );

        assert!(result.entries.is_empty());
        assert_eq!(result.refusals, [StopRefusal::ProtectedPid {
            owner: ProcessOwner::Dispatch { dispatch_id: 7 },
            pid: 1,
        }]);
    }
}
