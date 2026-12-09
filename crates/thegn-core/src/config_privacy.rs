//! Privacy scrub policy configured by `[privacy]`.

use serde::{Deserialize, Serialize};

/// Filesystem and output policy for `thegn scrub` and lane hooks.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct PrivacyConfig {
    /// Optional guard command. Empty selects tracked text files.
    pub guard: String,
    /// Additional private literals and their public replacements.
    pub replacements: Vec<crate::privacy_scrub::Replacement>,
    /// Output classes scrubbed in memory by lane integrations.
    pub hooks: Vec<String>,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            guard: "python3 -B test/privacy_guard.py".into(),
            replacements: Vec::new(),
            hooks: vec!["pre-commit-lane".into(), "brief".into(), "report".into()],
        }
    }
}
