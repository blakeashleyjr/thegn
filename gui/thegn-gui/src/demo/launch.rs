//! Small deterministic catalog and session replies for the demo.

use thegn_proto::control_dto::{
    LaunchCatalogEntry, LaunchCatalogReply, LaunchOpenReply, SessionInfo,
};

pub(super) fn catalog() -> LaunchCatalogReply {
    let entry = |id: &str, label: &str, kind: &str, description: &str, launchable: bool| {
        LaunchCatalogEntry {
            id: id.into(),
            label: label.into(),
            kind: kind.into(),
            description: description.into(),
            launchable,
        }
    };
    LaunchCatalogReply {
        entries: vec![
            entry(
                "preset:review",
                "Code review",
                "preset",
                "Two panes for review and tests",
                true,
            ),
            entry(
                "agent:claude",
                "Claude",
                "agent",
                "Interactive coding agent",
                true,
            ),
            entry(
                "tool:lazygit",
                "Lazygit",
                "tool",
                "Git terminal interface",
                true,
            ),
            entry("shell", "Shell", "shell", "Interactive shell", true),
            entry(
                "tool:missing",
                "Unavailable tool",
                "tool",
                "Not configured on this daemon",
                false,
            ),
        ],
    }
}

pub(super) fn open(id: &str, serial: u32, worktree: &str, rows: u16, cols: u16) -> LaunchOpenReply {
    let programs: &[&str] = match id {
        "preset:review" => &["cargo", "claude"],
        "agent:claude" => &["claude"],
        "tool:lazygit" => &["lazygit"],
        "shell" => &["zsh"],
        _ => &[],
    };
    LaunchOpenReply {
        sessions: programs
            .iter()
            .enumerate()
            .map(|(offset, program)| SessionInfo {
                id: format!("launch-{program}-{:04}", serial + offset as u32),
                worktree: Some(worktree.to_owned()),
                program: (*program).into(),
                cwd: Some(worktree.to_owned()),
                rows,
                cols,
                created_at_ms: 0,
                attached_clients: 0,
                error_active: false,
                lease_expires_at: None,
                pid: None,
                exited_at_ms: None,
                exit_code: None,
                ..SessionInfo::default()
            })
            .collect(),
        split: id == "preset:review",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_launch_mints_fresh_sessions_with_the_catalog_program_and_requested_geometry() {
        let a = open("tool:lazygit", 7, "/demo/worktree", 41, 79);
        let b = open("tool:lazygit", 8, "/demo/worktree", 41, 79);
        assert_eq!(a.sessions.len(), 1);
        assert_eq!(a.sessions[0].program, "lazygit");
        assert_eq!(a.sessions[0].worktree.as_deref(), Some("/demo/worktree"));
        assert_eq!((a.sessions[0].rows, a.sessions[0].cols), (41, 79));
        assert_ne!(a.sessions[0].id, b.sessions[0].id);
        assert_ne!(a.sessions[0].id, "top-a1b2");
    }
}
