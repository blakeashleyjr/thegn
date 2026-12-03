//! Per-repository merge conflict strategy configuration.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::config_enum;

config_enum! {
    /// Pure conflict strategy used for a configured path pattern.
    pub enum MergeStrategyKind: "merge conflict strategy" {
        JsonArrayUnion = "json-array-union",
        Union = "union",
    } default = Union;
}

/// One configured path strategy.
///
/// A strategy may be written as a string for the defaults, or as a table to
/// select the JSON identity and sort keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeStrategyRule {
    /// The pure strategy to apply to matching paths.
    pub strategy: MergeStrategyKind,
    /// Dotted JSON field used to identify array entries; defaults to the full
    /// JSON value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_key: Option<String>,
    /// Dotted JSON field used for stable output ordering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_key: Option<String>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(untagged)]
enum MergeStrategyRuleSchema {
    Shorthand(MergeStrategyKind),
    Detailed {
        strategy: MergeStrategyKind,
        #[serde(default)]
        identity_key: Option<String>,
        #[serde(default)]
        sort_key: Option<String>,
    },
}

impl JsonSchema for MergeStrategyRule {
    fn schema_name() -> String {
        "MergeStrategyRule".to_owned()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        MergeStrategyRuleSchema::json_schema(generator)
    }
}

impl<'de> Deserialize<'de> for MergeStrategyRule {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Shorthand(MergeStrategyKind),
            Detailed {
                strategy: MergeStrategyKind,
                #[serde(default)]
                identity_key: Option<String>,
                #[serde(default)]
                sort_key: Option<String>,
            },
        }

        match Input::deserialize(deserializer)? {
            Input::Shorthand(strategy) => Ok(Self {
                strategy,
                identity_key: None,
                sort_key: None,
            }),
            Input::Detailed {
                strategy,
                identity_key,
                sort_key,
            } => Ok(Self {
                strategy,
                identity_key,
                sort_key,
            }),
        }
    }
}

/// Trusted merge behavior for repository files.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct MergeConfig {
    /// Path patterns and their conflict strategy. More-specific patterns are
    /// selected by the integrating caller.
    pub strategies: BTreeMap<String, MergeStrategyRule>,
}

impl MergeConfig {
    /// Return the most-specific matching rule for a repository-relative path.
    ///
    /// Patterns support `*` for any number of characters within one path
    /// component and `**` across path components.
    pub fn strategy_for(&self, path: &str) -> Option<&MergeStrategyRule> {
        self.strategies
            .iter()
            .filter(|(pattern, _)| path_pattern_matches(pattern, path))
            .max_by_key(|(pattern, _)| pattern_specificity(pattern))
            .map(|(_, rule)| rule)
    }
}

fn path_pattern_matches(pattern: &str, path: &str) -> bool {
    let pattern_parts = pattern.split('/').collect::<Vec<_>>();
    let path_parts = path.split('/').collect::<Vec<_>>();
    let mut p = 0;
    let mut q = 0;
    while p < pattern_parts.len() && q < path_parts.len() {
        if pattern_parts[p] == "**" {
            if p + 1 == pattern_parts.len() {
                return true;
            }
            let suffix = &pattern_parts[p + 1..];
            return (q..=path_parts.len()).any(|start| {
                suffix.len() <= path_parts.len() - start
                    && suffix
                        .iter()
                        .zip(&path_parts[start..])
                        .all(|(pattern, path)| component_matches(pattern, path))
            });
        }
        if !component_matches(pattern_parts[p], path_parts[q]) {
            return false;
        }
        p += 1;
        q += 1;
    }
    p == pattern_parts.len() && q == path_parts.len()
}

fn component_matches(pattern: &str, value: &str) -> bool {
    let mut remaining = value;
    let mut pieces = pattern.split('*').peekable();
    if let Some(first) = pieces.next() {
        if !remaining.starts_with(first) {
            return false;
        }
        remaining = &remaining[first.len()..];
    }
    while let Some(piece) = pieces.next() {
        if pieces.peek().is_none() && piece.is_empty() {
            return true;
        }
        let Some(index) = remaining.find(piece) else {
            return false;
        };
        remaining = &remaining[index + piece.len()..];
    }
    pattern.ends_with('*') || remaining.is_empty()
}

fn pattern_specificity(pattern: &str) -> (usize, std::cmp::Reverse<usize>) {
    (
        pattern
            .chars()
            .filter(|character| *character != '*')
            .count(),
        std::cmp::Reverse(pattern.matches('*').count()),
    )
}

#[cfg(test)]
mod tests {
    use super::{MergeConfig, MergeStrategyKind};

    #[test]
    fn merge_strategy_config_parses_shorthand_and_custom_json_keys() {
        let config: MergeConfig = toml::from_str(
            r#"
                [strategies]
                "delivery/*.json" = "json-array-union"
                "delivery/index.json" = { strategy = "json-array-union", identity_key = "change", sort_key = "change" }
                "CHANGELOG.md" = "union"
            "#,
        )
        .expect("merge strategy config parses");

        let index = config
            .strategy_for("delivery/index.json")
            .expect("exactly matched registry rule");
        assert_eq!(index.strategy, MergeStrategyKind::JsonArrayUnion);
        assert_eq!(index.identity_key.as_deref(), Some("change"));
        assert_eq!(index.sort_key.as_deref(), Some("change"));
        assert_eq!(
            config
                .strategy_for("delivery/issues.json")
                .map(|rule| rule.strategy),
            Some(MergeStrategyKind::JsonArrayUnion)
        );
        assert_eq!(
            config
                .strategy_for("CHANGELOG.md")
                .map(|rule| rule.strategy),
            Some(MergeStrategyKind::Union)
        );
    }

    #[test]
    fn more_specific_patterns_win() {
        let config: MergeConfig = toml::from_str(
            r#"
                [strategies]
                "delivery/*.json" = "union"
                "delivery/index.json" = "json-array-union"
            "#,
        )
        .expect("merge strategy config parses");

        assert_eq!(
            config
                .strategy_for("delivery/index.json")
                .map(|rule| rule.strategy),
            Some(MergeStrategyKind::JsonArrayUnion)
        );
    }

    #[test]
    fn config_root_parses_merge_strategy_rules() {
        let config: crate::config::Config = toml::from_str(
            r#"
                [merge.strategies]
                "delivery/*.json" = "json-array-union"
            "#,
        )
        .expect("configuration accepts merge strategies");

        assert_eq!(
            config
                .merge
                .strategy_for("delivery/index.json")
                .map(|rule| rule.strategy),
            Some(MergeStrategyKind::JsonArrayUnion)
        );
    }
}
