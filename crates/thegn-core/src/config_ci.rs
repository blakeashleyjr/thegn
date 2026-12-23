//! The `[ci]` config family — cross-provider CI/CD inspection (AV group).
//! Provider-agnostic knobs plus per-provider endpoint/token sub-tables for
//! implemented providers only (reserved kinds carry no sub-table). Kept in
//! a sibling module (rather than the god-file `config.rs`) per the file-size
//! ratchet; `config.rs` re-exports everything here.

use serde::{Deserialize, Serialize};

use crate::config::{config_enum, config_warn};

/// Maximum number of CI runs accepted from config or the CLI.
pub const MAX_CI_RUNS: usize = 200;
/// Maximum number of terminal runs whose failed logs may be cached.
pub const MAX_CI_LOG_CACHE_RUNS: usize = 20;

config_enum! {
    /// Active CI provider for the CI panel/view (AV group). `"auto"` picks the
    /// provider from the worktree's CI-config files + git remote; `"none"`
    /// disables. GitHub reuses the existing `gh`/`GH_TOKEN` auth (no sub-table).
    pub enum CiProviderKind : "ci provider" {
        Auto       = "auto",
        None       = "none",
        Github     = "github",
        Gitlab     = "gitlab",
        // Reserved: accepted by config so a future build can implement them
        // without a config-format change, rejected by `config validate
        // --strict` today. Do not add `[ci.<kind>]` sub-tables for these —
        // the provider-seams spec forbids config surface with nothing behind
        // it. File-based `auto` detection still recognises their CI files.
        Drone      = "drone" reserved,
        Woodpecker = "woodpecker" reserved,
        Jenkins    = "jenkins" reserved,
        Argo       = "argo" reserved,
    } default = Auto;
}

config_enum! {
    /// Policy for handing a failed CI job to the existing PR-queue agent.
    /// `auto` is guarded by trusted PR context and the effective PR queue.
    pub enum CiAutofixMode: "CI autofix mode" {
        Off = "off",
        Suggest = "suggest",
        Auto = "auto",
    } default = Off;
}

/// Trusted per-workspace refinement of `[ci.autofix]`. Repo-authored
/// `.thegn.*` files intentionally have no corresponding field and cannot
/// enable an agent handoff.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct CiAutofixOverlay {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<CiAutofixMode>,
}

impl CiAutofixOverlay {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none()
    }

    pub(crate) fn apply(&self, base: &mut CiAutofixConfig) {
        if let Some(mode) = self.mode {
            base.mode = mode;
        }
    }
}

/// `[ci.autofix]` — opt-in policy for the existing PR queue agent handoff.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct CiAutofixConfig {
    pub mode: CiAutofixMode,
}

impl Default for CiAutofixConfig {
    fn default() -> Self {
        Self {
            mode: CiAutofixMode::Off,
        }
    }
}

/// `[ci]` — cross-provider CI/CD inspection (AV group). Provider-agnostic knobs
/// here; per-provider endpoints/tokens in the sub-tables. Tokens accept the
/// `"env:VAR"` form resolved by `expand_env_ref`, so secrets stay out of the
/// file.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct CiConfig {
    /// Active provider; `"auto"` detects from the worktree.
    pub provider: CiProviderKind,
    /// Freshness window (seconds): non-forced refreshes (ticker, tab switch)
    /// skip while the cache is younger. `0` disables; `g` always refetches.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub ttl_secs: u64,
    /// Run-history refresh cadence (seconds), min 5 (a subprocess per poll).
    #[schemars(range(max = "crate::time_policy::MAX_CADENCE_SECS"))]
    pub poll_interval_secs: u64,
    /// How many recent runs to fetch and display.
    pub max_runs: usize,
    /// Cap on fetched log lines (the tail is kept); at most `ci_log::HARD_MAX_LOG_LINES`.
    pub log_tail_lines: usize,
    /// Number of recent terminal runs whose failed-job logs are persisted.
    /// `0` disables log persistence and background log fetching.
    pub log_cache_runs: usize,
    /// Hard per-entry byte cap for cached log tails.
    pub log_max_bytes: usize,
    /// Global default for the guarded CI-failure handoff.
    pub autofix: CiAutofixConfig,
    pub gitlab: GitLabCiConfig,
}

impl Default for CiConfig {
    fn default() -> Self {
        CiConfig {
            provider: CiProviderKind::Auto,
            ttl_secs: 30,
            poll_interval_secs: 30,
            max_runs: 50,
            log_tail_lines: 2000,
            log_cache_runs: 10,
            log_max_bytes: 1024 * 1024,
            autofix: CiAutofixConfig::default(),
            gitlab: GitLabCiConfig::default(),
        }
    }
}

impl CiConfig {
    /// Validate bounds that cannot be expressed by the generated schema.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.poll_interval_secs < 5 {
            errors.push("ci.poll_interval_secs: must be at least 5 seconds".into());
        }
        if self.max_runs == 0 {
            errors.push("ci.max_runs: must be greater than zero".into());
        } else if self.max_runs > MAX_CI_RUNS {
            errors.push(format!("ci.max_runs: must not exceed {MAX_CI_RUNS}"));
        }
        if self.log_cache_runs > MAX_CI_LOG_CACHE_RUNS {
            errors.push(format!(
                "ci.log_cache_runs: must not exceed {MAX_CI_LOG_CACHE_RUNS}"
            ));
        }
        if self.log_tail_lines == 0 {
            errors.push("ci.log_tail_lines: must be greater than zero".into());
        } else if self.log_tail_lines > crate::ci_log::HARD_MAX_LOG_LINES {
            errors.push(format!(
                "ci.log_tail_lines: must not exceed {}",
                crate::ci_log::HARD_MAX_LOG_LINES
            ));
        }
        if self.log_max_bytes == 0 {
            errors.push("ci.log_max_bytes: must be greater than zero".into());
        }
        if self.log_max_bytes > crate::ci_log::HARD_MAX_LOG_BYTES {
            errors.push(format!(
                "ci.log_max_bytes: must not exceed {} bytes",
                crate::ci_log::HARD_MAX_LOG_BYTES
            ));
        }
        errors
    }
}

/// `[ci.gitlab]` — GitLab CI. `host` empty ⇒ gitlab.com; set it for self-hosted.
#[derive(Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct GitLabCiConfig {
    pub host: String,
    /// API token. Use `"env:GITLAB_TOKEN"` to read from the environment.
    pub token: String,
}

impl std::fmt::Debug for GitLabCiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token may be a literal credential; keep Debug (and therefore any
        // `Config` Debug) from becoming a secret disclosure path.
        f.debug_struct("GitLabCiConfig")
            .field("host", &self.host)
            .field(
                "token",
                &if self.token.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .finish()
    }
}

impl Default for GitLabCiConfig {
    fn default() -> Self {
        GitLabCiConfig {
            host: String::new(),
            token: "env:GITLAB_TOKEN".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci_log::HARD_MAX_LOG_LINES;

    #[test]
    fn ci_run_and_log_cache_bounds_validate() {
        assert!(CiConfig::default().validate().is_empty());

        assert!(
            CiConfig {
                max_runs: 0,
                ..CiConfig::default()
            }
            .validate()
            .iter()
            .any(|error| error == "ci.max_runs: must be greater than zero")
        );

        assert!(
            CiConfig {
                max_runs: MAX_CI_RUNS + 1,
                ..CiConfig::default()
            }
            .validate()
            .iter()
            .any(|error| error == &format!("ci.max_runs: must not exceed {MAX_CI_RUNS}"))
        );

        assert!(
            CiConfig {
                log_cache_runs: MAX_CI_LOG_CACHE_RUNS + 1,
                ..CiConfig::default()
            }
            .validate()
            .iter()
            .any(|error| {
                error == &format!("ci.log_cache_runs: must not exceed {MAX_CI_LOG_CACHE_RUNS}")
            })
        );
    }

    #[test]
    fn ci_log_tail_lines_bound_validates() {
        assert!(
            CiConfig {
                log_tail_lines: HARD_MAX_LOG_LINES,
                ..CiConfig::default()
            }
            .validate()
            .is_empty()
        );

        let expected = format!("ci.log_tail_lines: must not exceed {HARD_MAX_LOG_LINES}");
        for log_tail_lines in [HARD_MAX_LOG_LINES + 1, usize::MAX] {
            let errors = CiConfig {
                log_tail_lines,
                ..CiConfig::default()
            }
            .validate();
            assert_eq!(errors, vec![expected.clone()]);
        }

        let errors = CiConfig {
            log_tail_lines: 0,
            ..CiConfig::default()
        }
        .validate();
        assert!(
            errors
                .iter()
                .any(|error| error == "ci.log_tail_lines: must be greater than zero")
        );
        assert!(!errors.iter().any(|error| error == &expected));
    }

    #[test]
    fn gitlab_ci_config_debug_redacts_token() {
        let cfg = CiConfig {
            gitlab: GitLabCiConfig {
                host: "gitlab.example".into(),
                token: "glpat-debug-sentinel".into(),
            },
            ..CiConfig::default()
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("glpat-debug-sentinel"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(debug.contains("gitlab.example"), "{debug}");
        assert_eq!(
            format!("{:?}", GitLabCiConfig::default()),
            "GitLabCiConfig { host: \"\", token: \"<redacted>\" }"
        );
        assert_eq!(
            format!(
                "{:?}",
                GitLabCiConfig {
                    host: String::new(),
                    token: String::new(),
                }
            ),
            "GitLabCiConfig { host: \"\", token: \"\" }"
        );
    }
}
