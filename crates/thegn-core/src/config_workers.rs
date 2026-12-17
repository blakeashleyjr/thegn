//! `[workers]` routing and budget defaults for agent-only providers.

use serde::{Deserialize, Serialize};

use crate::config::{config_enum, config_warn};

config_enum! {
    /// Worker routing preference. Metered routes still require
    /// `allow_metered = true` and must satisfy the configured budget.
    pub enum WorkerRoute: "worker route" {
        Auto = "auto", Included = "included", Metered = "metered",
    } default = Auto;
}

config_enum! {
    /// Default model effort sent to providers that support effort selection.
    pub enum WorkerEffort: "worker effort" {
        Low = "low", Medium = "medium", High = "high", Max = "max",
    } default = Medium;
}

/// Agent-only provider routing and spend limits.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct WorkersConfig {
    /// Preferred worker route: auto, included allocation, or metered capacity.
    pub route: WorkerRoute,
    /// Permit usage-billed providers. Disabled by default.
    pub allow_metered: bool,
    /// Minimum available local capacity, as a percentage, before dispatch.
    pub min_headroom_pct: u8,
    /// Maximum number of active workers across providers. Zero refuses all dispatches.
    pub max_active: usize,
    /// Maximum metered spend per UTC day in USD. Zero disables metered spend.
    pub metered_daily_usd: f64,
    /// Optional model override for worker requests.
    pub default_model: String,
    /// Default model effort.
    pub default_effort: WorkerEffort,
    /// Optional per-worker budget in USD. Zero means no global budget override.
    /// A metered worker without any budget is refused.
    pub default_budget_usd: f64,
    /// Seconds a finished, unbound worker stays unchanged before the worker
    /// reaper archives it. Zero disables idle archiving.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub idle_archive_after_secs: u64,
    /// Let agents raise a worker budget through MCP. CLI and HTTP raises
    /// (write scope) are always allowed. Disabled by default.
    pub agents_may_raise_budget: bool,
}

impl WorkersConfig {
    /// Validate worker admission policy before any provider dispatch.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.min_headroom_pct > 100 {
            errors.push("workers.min_headroom_pct must be between 0 and 100".to_string());
        }
        if !self.metered_daily_usd.is_finite() || self.metered_daily_usd < 0.0 {
            errors.push("workers.metered_daily_usd must be finite and non-negative".to_string());
        }
        if !self.default_budget_usd.is_finite() || self.default_budget_usd < 0.0 {
            errors.push("workers.default_budget_usd must be finite and non-negative".to_string());
        }
        errors
    }
}

impl Default for WorkersConfig {
    fn default() -> Self {
        Self {
            route: WorkerRoute::Auto,
            allow_metered: false,
            min_headroom_pct: 10,
            max_active: 4,
            metered_daily_usd: 0.0,
            default_model: String::new(),
            default_effort: WorkerEffort::Medium,
            default_budget_usd: 0.0,
            idle_archive_after_secs: DEFAULT_IDLE_ARCHIVE_AFTER_SECS,
            agents_may_raise_budget: false,
        }
    }
}

/// One day: long enough to read a result, short enough to bound provider storage.
pub const DEFAULT_IDLE_ARCHIVE_AFTER_SECS: u64 = 24 * 60 * 60;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_config_parses_defaults_and_explicit_limits() {
        let defaults: WorkersConfig = toml::from_str("").unwrap();
        assert_eq!(defaults.route, WorkerRoute::Auto);
        assert!(!defaults.allow_metered);
        assert_eq!(defaults.metered_daily_usd, 0.0);
        assert_eq!(
            defaults.idle_archive_after_secs,
            DEFAULT_IDLE_ARCHIVE_AFTER_SECS
        );
        assert!(!defaults.agents_may_raise_budget);
        let configured: WorkersConfig = toml::from_str(
            r#"route = "included"
allow_metered = true
min_headroom_pct = 35
max_active = 7
default_effort = "high"
idle_archive_after_secs = 0
"#,
        )
        .unwrap();
        assert_eq!(configured.route, WorkerRoute::Included);
        assert!(configured.allow_metered);
        assert_eq!(configured.min_headroom_pct, 35);
        assert_eq!(configured.max_active, 7);
        assert_eq!(configured.default_effort, WorkerEffort::High);
        assert_eq!(configured.idle_archive_after_secs, 0);
    }

    #[test]
    fn workers_config_rejects_unknown_enum_values() {
        for (body, key) in [
            ("route = \"automatic\"", "workers.route"),
            ("default_effort = \"extreme\"", "workers.default_effort"),
        ] {
            assert!(
                crate::config_validate::validate_diagnostics(&format!("[workers]\n{body}"))
                    .iter()
                    .any(|diagnostic| diagnostic.message.contains(key)),
                "strict config validation must reject {body}"
            );
        }
    }

    #[test]
    fn workers_admission_accepts_boundaries_and_rejects_invalid_budgets() {
        for pct in [0, 100] {
            let config = WorkersConfig {
                min_headroom_pct: pct,
                ..Default::default()
            };
            assert!(config.validate().is_empty(), "{pct}");
        }
        let zero_spend = WorkersConfig::default();
        assert_eq!(zero_spend.metered_daily_usd, 0.0);
        assert!(zero_spend.validate().is_empty());
        let zero_concurrency = WorkersConfig {
            max_active: 0,
            ..Default::default()
        };
        assert!(zero_concurrency.validate().is_empty());
        let invalid = [
            WorkersConfig {
                min_headroom_pct: 101,
                ..Default::default()
            },
            WorkersConfig {
                metered_daily_usd: -1.0,
                ..Default::default()
            },
            WorkersConfig {
                metered_daily_usd: f64::NAN,
                ..Default::default()
            },
            WorkersConfig {
                default_budget_usd: -1.0,
                ..Default::default()
            },
            WorkersConfig {
                default_budget_usd: f64::INFINITY,
                ..Default::default()
            },
        ];
        for config in invalid {
            assert!(!config.validate().is_empty(), "{config:?}");
        }
    }
}
