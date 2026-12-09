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
        if rule.to.contains(&rule.from) {
            return Err(format!(
                "privacy replacement for {:?} recreates the private string",
                rule.from
            ));
        }
    }
    let mut ordered = rules.to_vec();
    ordered.sort_by(|a, b| b.from.len().cmp(&a.from.len()).then_with(|| a.from.cmp(&b.from)));
    for earlier in &ordered {
        if ordered.iter().any(|rule| earlier.to.contains(&rule.from)) {
            return Err(format!(
                "privacy replacement for {:?} contains a configured private string",
                earlier.from
            ));
        }
    }
    Ok(ordered)
}

/// Apply validated replacements in deterministic, most-specific-first order.
pub fn scrub(input: &str, rules: &[Replacement]) -> Result<String, String> {
    let ordered = ordered_rules(rules)?;
    Ok(ordered
        .iter()
        .fold(input.to_owned(), |text, rule| text.replace(&rule.from, &rule.to)))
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
        rules.push(Replacement { from: format!("{home}/"), to: "~/".into() });
    }
    if let Some(user) = username.filter(|s| !s.is_empty()) {
        rules.push(Replacement { from: user.to_owned(), to: "<user>".into() });
    }
    for root in worktrees {
        let root = root.trim_end_matches('/');
        if !root.is_empty() {
            rules.push(Replacement { from: format!("{root}/"), to: "<worktree>/".into() });
        }
    }
    for host in hosts.iter().filter(|host| !host.trim().is_empty()) {
        rules.push(Replacement { from: host.clone(), to: "the build host".into() });
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn more_specific_worktree_rule_runs_before_home_rule() {
        let rules = vec![
            Replacement { from: "/home/alice/".into(), to: "~/".into() },
            Replacement { from: "/home/alice/worktrees/demo/".into(), to: "<worktree>/".into() },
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
        let rules = vec![Replacement { from: "secret".into(), to: "secret placeholder".into() }];
        assert!(ordered_rules(&rules).is_err());
    }
}
