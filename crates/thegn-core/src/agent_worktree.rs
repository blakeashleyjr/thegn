//! Pure recognition of worktrees created by coding-agent harnesses.

/// Default branch pattern for Claude Code's isolated worktrees. Its path
/// rule is checked separately because the wildcard must not cross a directory.
pub const DEFAULT_PATTERNS: &[&str] = &["branch:worktree-agent-*"];

/// Whether a worktree matches a built-in or configured harness pattern.
///
/// Patterns use `path:` or `branch:` followed by a glob where `*` matches any
/// sequence and `?` matches one character. Configured patterns supplement the
/// built-in Claude Code patterns.
pub fn matches(path: &str, branch: &str, configured: &[String]) -> bool {
    (path
        .rsplit_once("/.claude/worktrees/")
        .is_some_and(|(_, child)| child.starts_with("agent-") && !child.contains('/')))
        || DEFAULT_PATTERNS
            .iter()
            .copied()
            .chain(configured.iter().map(String::as_str))
            .any(|pattern| {
                let Some((kind, glob)) = pattern.split_once(':') else {
                    return false;
                };
                let value = match kind {
                    "path" => path,
                    "branch" => branch,
                    _ => return false,
                };
                glob_matches(glob, value)
            })
}

fn glob_matches(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let mut previous = vec![false; value.len() + 1];
    previous[0] = true;
    for token in pattern {
        let mut next = vec![false; value.len() + 1];
        match token {
            '*' => {
                next[0] = previous[0];
                for index in 1..=value.len() {
                    next[index] = previous[index] || next[index - 1];
                }
            }
            '?' => {
                next[1..].copy_from_slice(&previous[..value.len()]);
            }
            literal => {
                for index in 1..=value.len() {
                    next[index] = previous[index - 1] && value[index - 1] == literal;
                }
            }
        }
        previous = next;
    }
    previous[value.len()]
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn recognizes_claude_code_path_and_branch_patterns() {
        assert!(matches(
            "/repo/.claude/worktrees/agent-a8d6f",
            "feature",
            &[]
        ));
        assert!(!matches(
            "/repo/.claude/worktrees/agent-a/ordinary",
            "feature",
            &[]
        ));
        assert!(matches("/repo/ordinary", "worktree-agent-a8d6f", &[]));
        assert!(matches("/repo/other", "worktree-agent-a8d6f", &[]));
        assert!(!matches(
            "/repo/.claude/worktrees/worker-a8d6f",
            "feature",
            &[]
        ));
    }

    #[test]
    fn recognizes_configured_path_and_branch_patterns() {
        let patterns = vec![
            "path:**/.codex/lanes/worker-*".to_string(),
            "branch:agent/pi-*".to_string(),
        ];
        assert!(matches(
            "/repo/.codex/lanes/worker-12",
            "feature",
            &patterns
        ));
        assert!(matches("/repo/other", "agent/pi-task", &patterns));
        assert!(!matches("/repo/.codex/lanes/worker-12", "feature", &[]));
    }
}
