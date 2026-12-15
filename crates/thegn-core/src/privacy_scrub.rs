//! Ordered privacy replacements shared by the scrub command and lane outputs.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Replacement {
    /// Private literal to replace.
    pub from: String,
    /// Public placeholder. It must not contain another configured private literal.
    pub to: String,
}

/// Return configured replacements ordered from most specific to least specific.
pub fn ordered_rules(rules: &[Replacement]) -> Result<Vec<Replacement>, String> {
    for rule in rules {
        if rule.from.is_empty() {
            return Err("privacy replacement `from` must not be empty".into());
        }
    }
    let mut ordered = rules.to_vec();
    ordered.sort_by(|a, b| {
        b.from
            .len()
            .cmp(&a.from.len())
            .then_with(|| a.from.cmp(&b.from))
    });
    for replacement in &ordered {
        if ordered
            .iter()
            .any(|rule| replacement.to.contains(&rule.from))
        {
            return Err("privacy replacement output contains a configured private pattern".into());
        }
    }
    Ok(ordered)
}

/// Apply validated replacements in deterministic, most-specific-first order.
pub fn scrub(input: &str, rules: &[Replacement]) -> Result<String, String> {
    let ordered = ordered_rules(rules)?;
    let mut current = input.to_owned();
    // Replacements may join surrounding bytes into another configured source
    // (`a -> b`, `bc -> X`, input `ac`). Iterate to a fixed point. Validation
    // prohibits replacement cycles, so this converges while preserving the
    // idempotent public contract.
    for _ in 0..=ordered.len() {
        let next = ordered.iter().fold(current.clone(), |text, rule| {
            if rule.from.contains("/*/") {
                replace_one_segment_glob(&text, &rule.from, &rule.to)
            } else if rule.to == "<user>" || rule.to == "the build host" || rule.to == "<worktree>"
            {
                replace_tokens(&text, &rule.from, &rule.to)
            } else {
                text.replace(&rule.from, &rule.to)
            }
        });
        if next == current {
            return Ok(current);
        }
        current = next;
    }
    Err("privacy replacement rules do not converge".into())
}

fn replace_one_segment_glob(input: &str, pattern: &str, replacement: &str) -> String {
    let Some((prefix, suffix)) = pattern.split_once("/*/") else {
        return input.replace(pattern, replacement);
    };
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(prefix) {
        let after_prefix = &rest[start + prefix.len()..];
        let Some(candidate) = after_prefix.strip_prefix('/') else {
            output.push_str(&rest[..start]);
            output.push_str(&rest[start..]);
            return output;
        };
        let boundary = candidate
            .char_indices()
            .find(|(_, ch)| *ch == '/' || ch.is_whitespace());
        let (segment, remainder, has_descendant) = match boundary {
            Some((index, '/')) => (&candidate[..index], &candidate[index + 1..], true),
            Some((index, _)) => (&candidate[..index], &candidate[index..], false),
            None => (candidate, "", false),
        };
        if !segment.is_empty() && (suffix.is_empty() || remainder.starts_with(suffix)) {
            output.push_str(&rest[..start]);
            if has_descendant {
                output.push_str(replacement);
                rest = &remainder[suffix.len()..];
            } else {
                output.push_str(replacement.trim_end_matches('/'));
                rest = remainder;
            }
        } else {
            output.push_str(&rest[..start + prefix.len() + 1]);
            rest = candidate;
        }
    }
    output.push_str(rest);
    output
}

fn replace_tokens(input: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find(from) {
        let end = index + from.len();
        let before = rest[..index].chars().next_back();
        let after = rest[end..].chars().next();
        let boundary = |ch: Option<char>| {
            ch.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        };
        out.push_str(&rest[..index]);
        if boundary(before) && boundary(after) {
            out.push_str(to);
        } else {
            out.push_str(from);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Build default literal replacements from an isolated environment and config.
pub fn environment_rules(
    home: Option<&str>,
    username: Option<&str>,
    hosts: &[String],
    worktrees: &[String],
) -> Vec<Replacement> {
    let mut rules = Vec::new();
    if let Some(home) = home.filter(|s| !s.is_empty()) {
        let home = home.trim_end_matches('/');
        rules.push(Replacement {
            from: format!("{home}/"),
            to: "~/".into(),
        });
    }
    if let Some(user) = username.filter(|s| !s.is_empty()) {
        rules.push(Replacement {
            from: user.to_owned(),
            to: "<user>".into(),
        });
    }
    for root in worktrees {
        let root = root.trim_end_matches('/');
        if !root.is_empty() {
            rules.push(Replacement {
                from: root.to_owned(),
                to: "<worktree>".into(),
            });
        }
    }
    for host in hosts.iter().filter(|host| !host.trim().is_empty()) {
        rules.push(Replacement {
            from: host.clone(),
            to: "the build host".into(),
        });
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn more_specific_worktree_rule_runs_before_home_rule() {
        let rules = vec![
            Replacement {
                from: "/home/alice/".into(),
                to: "~/".into(),
            },
            Replacement {
                from: "/home/alice/worktrees/demo/".into(),
                to: "<worktree>/".into(),
            },
        ];
        assert_eq!(
            scrub("/home/alice/worktrees/demo/src/main.rs", &rules).unwrap(),
            "<worktree>/src/main.rs"
        );
    }

    #[test]
    fn fake_environment_builds_home_user_and_host_rules() {
        let rules = environment_rules(
            Some("/home/tester"),
            Some("tester"),
            &["build-host-1".into()],
            &["/home/tester/worktrees/demo".into()],
        );
        let got = scrub("/home/tester/worktrees/demo build-host-1", &rules).unwrap();
        assert_eq!(got, "<worktree> the build host");
    }

    #[test]
    fn replacement_text_cannot_reintroduce_private_literals() {
        let rules = vec![Replacement {
            from: "secret".into(),
            to: "secret placeholder".into(),
        }];
        assert!(ordered_rules(&rules).is_err());
    }

    #[test]
    fn replacements_are_idempotent_when_rules_join_across_a_boundary() {
        let rules = vec![
            Replacement {
                from: "bc".into(),
                to: "X".into(),
            },
            Replacement {
                from: "a".into(),
                to: "b".into(),
            },
        ];
        let once = scrub("ac", &rules).unwrap();
        assert_eq!(once, "X");
        assert_eq!(scrub(&once, &rules).unwrap(), once);
    }

    #[test]
    fn usernames_and_hosts_match_only_as_standalone_tokens() {
        // A host named like a word in "the build host" would trip the
        // replacement-output guard, so the fixture host is `gpu1`.
        let rules = environment_rules(None, Some("sam"), &["gpu1".into()], &[]);
        assert_eq!(
            scrub("sam samwise x-gpu1 gpu1.", &rules).unwrap(),
            "<user> samwise x-gpu1 the build host."
        );
    }

    #[test]
    fn worktree_glob_replaces_bare_root_and_descendants() {
        let rules = vec![Replacement {
            from: "/worktrees/*/".into(),
            to: "<worktree>/".into(),
        }];
        assert_eq!(
            scrub("/worktrees/demo /worktrees/demo/src/a.rs", &rules).unwrap(),
            "<worktree> <worktree>/src/a.rs"
        );
    }

    #[test]
    fn worktree_root_does_not_match_a_longer_neighbor_path() {
        let rules = environment_rules(None, None, &[], &["/repo/tree".into()]);
        assert_eq!(
            scrub("/repo/tree /repo/tree/src /repo/tree-old", &rules).unwrap(),
            "<worktree> <worktree>/src /repo/tree-old"
        );
    }

    #[test]
    fn environment_rules_cover_account_paths_commands_and_ssh_targets() {
        let rules = environment_rules(
            Some("/home/sam"),
            Some("sam"),
            &["build-host-1".into()],
            &["/home/sam/worktrees/demo".into()],
        );
        assert_eq!(
            scrub(
                "cd /home/sam/worktrees/demo; ssh sam@build-host-1; Host build-host-1; ~/.ssh/config",
                &rules
            )
            .unwrap(),
            "cd <worktree>; ssh <user>@the build host; Host the build host; ~/.ssh/config"
        );
    }
}
