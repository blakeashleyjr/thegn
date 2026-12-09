//! `[workers]` routing and budget defaults for agent-only providers.

use serde::{Deserialize, Serialize};

use crate::config::config_enum;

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
    /// Maximum number of active workers across providers.
    pub max_active: usize,
    /// Maximum metered spend per UTC day in USD. Zero disables metered spend.
    pub metered_daily_usd: f64,
    /// Optional model override for worker requests.
    pub default_model: String,
    /// Default model effort.
    pub default_effort: WorkerEffort,
    /// Optional per-worker budget in USD.
    pub default_budget_usd: f64,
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_config_parses_defaults_and_explicit_limits() {
        let defaults: WorkersConfig = toml::from_str("").unwrap();
        assert_eq!(defaults.route, WorkerRoute::Auto);
        assert!(!defaults.allow_metered);
        assert_eq!(defaults.metered_daily_usd, 0.0);
        let configured: WorkersConfig = toml::from_str(
            r#"route = "included"
allow_metered = true
min_headroom_pct = 35
max_active = 7
default_effort = "high"
"#,
        )
        .unwrap();
        assert_eq!(configured.route, WorkerRoute::Included);
        assert!(configured.allow_metered);
        assert_eq!(configured.min_headroom_pct, 35);
        assert_eq!(configured.max_active, 7);
        assert_eq!(configured.default_effort, WorkerEffort::High);
    }

    #[test]
    fn workers_config_rejects_unknown_enum_values() {
        assert!(toml::from_str::<WorkersConfig>("route = \"automatic\"").is_err());
        assert!(toml::from_str::<WorkersConfig>("default_effort = \"extreme\"").is_err());
    }
}
