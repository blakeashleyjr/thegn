//! Per-repository merge conflict strategy configuration.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{config_enum, config_warn};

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
    /// Dotted object field whose array is the registry governed by these keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub array_path: Option<String>,
    /// Optional ordering mode; `issue-number` sorts `THE-N` identifiers by N.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<String>,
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
        #[serde(default)]
        array_path: Option<String>,
        #[serde(default)]
        sort_order: Option<String>,
    },
}

impl JsonSchema for MergeStrategyRule {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "MergeStrategyRule".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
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
            Shorthand(String),
            Detailed(DetailedRule),
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct DetailedRule {
            strategy: String,
            #[serde(default)]
            identity_key: Option<String>,
            #[serde(default)]
            sort_key: Option<String>,
            #[serde(default)]
            array_path: Option<String>,
            #[serde(default)]
            sort_order: Option<String>,
        }

        match Input::deserialize(deserializer)? {
            Input::Shorthand(strategy) => Ok(Self {
                strategy: MergeStrategyKind::from_str_validated(&strategy)
                    .map_err(serde::de::Error::custom)?,
                identity_key: None,
                sort_key: None,
                array_path: None,
                sort_order: None,
            }),
            Input::Detailed(rule) => {
                let DetailedRule {
                    strategy,
                    identity_key,
                    sort_key,
                    array_path,
                    sort_order,
                } = rule;
                let strategy = MergeStrategyKind::from_str_validated(&strategy)
                    .map_err(serde::de::Error::custom)?;
                if sort_order
                    .as_deref()
                    .is_some_and(|value| value != "issue-number")
                {
                    return Err(serde::de::Error::custom(
                        "sort_order must be \"issue-number\"",
                    ));
                }
                if array_path.is_none()
                    && (identity_key.is_some() || sort_key.is_some() || sort_order.is_some())
                {
                    return Err(serde::de::Error::custom(
                        "array_path is required when JSON identity or sorting options are set",
                    ));
                }
                Ok(Self {
                    strategy,
                    identity_key,
                    sort_key,
                    array_path,
                    sort_order,
                })
            }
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
    /// Whether this trusted per-repository layer contributes any rules.
    pub fn is_empty(&self) -> bool {
        self.strategies.is_empty()
    }

    /// Overlay repository rules on top of the profile-wide defaults.
    pub fn apply(self, base: &mut Self) {
        base.strategies.extend(self.strategies);
    }

    /// Return the most-specific matching rule for a repository-relative path.
    ///
    /// Patterns support `*` for any number of characters within one path
    /// component and `**` across path components.
    pub fn strategy_for(&self, path: &str) -> Option<&MergeStrategyRule> {
        self.strategies
            .iter()
            .filter(|(pattern, _)| crate::pipeline_chunk::glob_match(pattern, path))
            .max_by_key(|(pattern, _)| {
                (
                    usize::from(!pattern.contains('*')),
                    pattern_specificity(pattern),
                )
            })
            .map(|(_, rule)| rule)
    }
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
                "delivery/index.json" = { strategy = "json-array-union", array_path = "entries", identity_key = "change", sort_key = "change" }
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
        assert_eq!(index.array_path.as_deref(), Some("entries"));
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
    fn path_globs_are_component_bounded_and_exact_paths_win() {
        let config: MergeConfig = toml::from_str(
            r#"
                [strategies]
                "**/CHANGELOG.md" = "union"
                "CHANGELOG.md" = "json-array-union"
                "delivery/**/index.json" = "union"
                "delivery/*.json" = "json-array-union"
            "#,
        )
        .expect("strategy globs parse");
        assert_eq!(
            config.strategy_for("CHANGELOG.md").unwrap().strategy,
            MergeStrategyKind::JsonArrayUnion
        );
        assert!(
            config
                .strategy_for("delivery/index.json/extra.toml")
                .is_none()
        );
        assert_eq!(
            config
                .strategy_for("delivery/example.json.json")
                .unwrap()
                .strategy,
            MergeStrategyKind::JsonArrayUnion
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

    #[test]
    fn detailed_rules_reject_unknown_options_and_strategies() {
        assert!(
            toml::from_str::<MergeConfig>(
                r#"
                [strategies]
                "*.json" = { strategy = "json-array-union", sort_kye = "change" }
            "#
            )
            .is_err()
        );
        assert!(
            toml::from_str::<MergeConfig>(
                r#"
                [strategies]
                "*.json" = { strategy = "json-array-union", identity_key = "issue" }
            "#
            )
            .is_err()
        );
        assert!(
            toml::from_str::<MergeConfig>(
                r#"
                [strategies]
                "*.json" = "guess"
            "#
            )
            .is_err()
        );
    }

    #[test]
    fn trusted_workspace_merge_rules_are_repository_specific() {
        let config: crate::config::Config = toml::from_str(
            r#"
                [workspace.alpha]
                repo_path = "/repos/alpha"
                [workspace.alpha.merge.strategies]
                "CHANGELOG.md" = "union"

                [workspace.beta]
                repo_path = "/repos/beta"
                [workspace.beta.merge.strategies]
                "CHANGELOG.md" = "json-array-union"
            "#,
        )
        .expect("trusted workspace strategy rules parse");
        assert_eq!(
            config
                .repo_merge(std::path::Path::new("/repos/alpha"))
                .strategy_for("CHANGELOG.md")
                .unwrap()
                .strategy,
            MergeStrategyKind::Union
        );
        assert_eq!(
            config
                .repo_merge(std::path::Path::new("/repos/beta"))
                .strategy_for("CHANGELOG.md")
                .unwrap()
                .strategy,
            MergeStrategyKind::JsonArrayUnion
        );
        assert!(
            toml::from_str::<crate::config::Config>(
                r#"
                [workspace.alpha.merge.strategies]
                "*.json" = "mystery"
            "#
            )
            .is_err()
        );
    }
}
