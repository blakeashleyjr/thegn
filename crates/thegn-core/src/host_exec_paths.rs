//! Worktree files that the host may execute or source after an agent run.
//!
//! This module is a pure path policy. Callers supply filesystem facts and
//! perform the resulting read-only binds.

use std::path::{Path, PathBuf};

/// Worktree paths used by host-executed tools and configuration.
pub const HOST_EXECUTED_WORKTREE_PATHS: &[&str] =
    &[".claude/", ".mcp.json", ".envrc", ".vscode/tasks.json"];

/// Facts collected without following symlinks for a host-executed path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostExecPathFacts {
    pub exists: bool,
    pub directory: bool,
    pub regular_file: bool,
    pub symlink: bool,
}

/// Existing, correctly typed host-executed paths beneath `worktree`.
///
/// Intermediate components (the `.vscode` of `.vscode/tasks.json`) must be
/// real directories too: `lstat` only declines to follow the final
/// component, so a symlinked parent would otherwise report its target's
/// file and pin a path outside the worktree.
pub fn existing_host_exec_pins<F>(worktree: &Path, mut facts: F) -> Vec<PathBuf>
where
    F: FnMut(&Path) -> HostExecPathFacts,
{
    HOST_EXECUTED_WORKTREE_PATHS
        .iter()
        .filter_map(|relative| {
            let trimmed = relative.trim_end_matches('/');
            let mut parent = worktree.to_path_buf();
            let mut components = trimmed.split('/').peekable();
            while let Some(component) = components.next() {
                if components.peek().is_none() {
                    break;
                }
                parent.push(component);
                let ancestor = facts(&parent);
                if !ancestor.exists || ancestor.symlink || !ancestor.directory {
                    return None;
                }
            }
            let path = worktree.join(trimmed);
            let entry = facts(&path);
            let valid_type = if relative.ends_with('/') {
                entry.directory
            } else {
                entry.regular_file
            };
            (entry.exists && !entry.symlink && valid_type).then_some(path)
        })
        .collect()
}

/// Host-executed entries beneath `worktree` that are symlinks, or sit below a
/// symlinked parent, and so cannot be pinned: a bind would pin the target while
/// the link itself stays replaceable from the writable worktree.
///
/// A missing component stops the walk for that entry and reports nothing.
pub fn symlinked_host_exec_entries<F>(worktree: &Path, mut facts: F) -> Vec<PathBuf>
where
    F: FnMut(&Path) -> HostExecPathFacts,
{
    HOST_EXECUTED_WORKTREE_PATHS
        .iter()
        .filter_map(|relative| {
            let trimmed = relative.trim_end_matches('/');
            let mut current = worktree.to_path_buf();
            for component in trimmed.split('/') {
                current.push(component);
                let entry = facts(&current);
                if !entry.exists {
                    return None;
                }
                if entry.symlink {
                    return Some(worktree.join(trimmed));
                }
            }
            None
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlinked_entry_and_symlinked_parent_are_reported() {
        let worktree = Path::new("/repo/wt");
        let found = symlinked_host_exec_entries(worktree, |path| {
            if path == worktree.join(".envrc") || path == worktree.join(".vscode") {
                HostExecPathFacts {
                    exists: true,
                    symlink: true,
                    ..HostExecPathFacts::default()
                }
            } else if path == worktree.join(".vscode/tasks.json") {
                HostExecPathFacts {
                    exists: true,
                    regular_file: true,
                    ..HostExecPathFacts::default()
                }
            } else {
                HostExecPathFacts::default()
            }
        });
        assert_eq!(
            found,
            [worktree.join(".envrc"), worktree.join(".vscode/tasks.json")]
        );
    }

    #[test]
    fn missing_and_real_entries_are_not_reported() {
        let worktree = Path::new("/repo/wt");
        let none = symlinked_host_exec_entries(worktree, |_| HostExecPathFacts::default());
        assert!(none.is_empty(), "{none:?}");
        let real = symlinked_host_exec_entries(worktree, |_| HostExecPathFacts {
            exists: true,
            directory: true,
            ..HostExecPathFacts::default()
        });
        assert!(real.is_empty(), "{real:?}");
    }

    #[test]
    fn only_existing_real_host_exec_entries_are_pinned() {
        let worktree = Path::new("/repo/wt");
        let pins = existing_host_exec_pins(worktree, |path| match path.file_name().unwrap() {
            name if name == ".claude" => HostExecPathFacts {
                exists: true,
                directory: true,
                ..HostExecPathFacts::default()
            },
            name if name == ".mcp.json" => HostExecPathFacts {
                exists: true,
                regular_file: true,
                ..HostExecPathFacts::default()
            },
            name if name == ".envrc" => HostExecPathFacts {
                exists: true,
                regular_file: true,
                symlink: true,
                ..HostExecPathFacts::default()
            },
            _ => HostExecPathFacts::default(),
        });
        assert_eq!(pins, [worktree.join(".claude"), worktree.join(".mcp.json")]);
    }

    #[test]
    fn nested_entry_below_a_symlinked_parent_is_not_pinned() {
        let worktree = Path::new("/repo/wt");
        let pins = existing_host_exec_pins(worktree, |path| {
            if path == worktree.join(".vscode") {
                HostExecPathFacts {
                    exists: true,
                    symlink: true,
                    ..HostExecPathFacts::default()
                }
            } else if path == worktree.join(".vscode/tasks.json") {
                // lstat follows the symlinked parent and reports its target.
                HostExecPathFacts {
                    exists: true,
                    regular_file: true,
                    ..HostExecPathFacts::default()
                }
            } else {
                HostExecPathFacts::default()
            }
        });
        assert!(pins.is_empty(), "{pins:?}");

        let pins = existing_host_exec_pins(worktree, |path| {
            if path == worktree.join(".vscode") {
                HostExecPathFacts {
                    exists: true,
                    directory: true,
                    ..HostExecPathFacts::default()
                }
            } else if path == worktree.join(".vscode/tasks.json") {
                HostExecPathFacts {
                    exists: true,
                    regular_file: true,
                    ..HostExecPathFacts::default()
                }
            } else {
                HostExecPathFacts::default()
            }
        });
        assert_eq!(pins, [worktree.join(".vscode/tasks.json")]);
    }
}
