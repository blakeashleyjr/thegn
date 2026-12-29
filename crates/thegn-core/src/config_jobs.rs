//! `[jobs]` — which configured env runs `thegn job run`.
//!
//! The selected runner is an explicit owner choice: it names an `[env.<name>]`
//! with a Sprites or Vercel provider, or an SSH placement. Nothing here holds
//! a credential.

use serde::{Deserialize, Serialize};

use crate::config::{Config, EnvConfig, EnvProviderConfig, EnvProviderKind};

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct JobsConfig {
    /// The `[env.<name>]` that runs `thegn job run`. Its provider must be
    /// `sprites` or `vercel`, or an SSH placement with a host. Empty = no runner
    /// selected (`job run` then needs `--runner <env>`).
    pub runner: String,
    /// Seconds a routed job waits for the runner to admit it before failing
    /// closed (a runner that is transiently unavailable). 0 = do not wait.
    pub admission_timeout_secs: u64,
    /// Longest wall clock one Sprites or Vercel job attempt may run, in seconds
    /// (floor 60). A ceiling: a job's own `--deadline` is clamped to it. A
    /// nonzero `[env.<name>.provider] job_attempt_deadline_secs` wins.
    #[schemars(range(min = 60, max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub attempt_deadline_secs: u64,
    /// Budget for moving a job's snapshot onto a Sprites or Vercel runner, in
    /// seconds (floor 30). It never counts against the attempt deadline. A
    /// nonzero `[env.<name>.provider] job_transfer_budget_secs` wins.
    #[schemars(range(min = 30, max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub transfer_budget_secs: u64,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            runner: String::new(),
            admission_timeout_secs: DEFAULT_ADMISSION_TIMEOUT_SECS,
            attempt_deadline_secs: DEFAULT_ATTEMPT_DEADLINE_SECS,
            transfer_budget_secs: DEFAULT_TRANSFER_BUDGET_SECS,
        }
    }
}

/// Default bound on the admission wait of a routed job.
pub const DEFAULT_ADMISSION_TIMEOUT_SECS: u64 = 30;

// policy: jobs.attempt_deadline_secs
/// Default ceiling on one provider job attempt.
pub const DEFAULT_ATTEMPT_DEADLINE_SECS: u64 = 30 * 60;

// policy: jobs.transfer_budget_secs
/// Default budget for moving a job's snapshot onto the runner.
pub const DEFAULT_TRANSFER_BUDGET_SECS: u64 = 15 * 60;

/// Smallest attempt deadline `config validate` accepts.
pub const MIN_ATTEMPT_DEADLINE_SECS: u64 = 60;

/// Smallest transfer budget `config validate` accepts.
pub const MIN_TRANSFER_BUDGET_SECS: u64 = 30;

/// Vercel's longest documented paid-plan sandbox session. The Vercel job runner
/// holds the same ceiling and refuses an attempt that does not fit it.
pub const VERCEL_SESSION_CEILING_SECS: u64 = 5 * 60 * 60;

/// Teardown room the Vercel job runner adds to the deadline and transfer budget.
pub const VERCEL_SANDBOX_SLACK_SECS: u64 = 5 * 60;

impl JobsConfig {
    /// The (attempt deadline, transfer budget) in seconds that a provider env's
    /// job runner uses: a nonzero per-env value wins, else the `[jobs]` value.
    pub fn attempt_budgets_secs(&self, pc: &EnvProviderConfig) -> (u64, u64) {
        let pick = |own: u64, inherited: u64| if own == 0 { inherited } else { own };
        let transfer = pick(pc.job_transfer_budget_secs, self.transfer_budget_secs);
        let deadline = pick(pc.job_attempt_deadline_secs, self.attempt_deadline_secs);
        let ceiling = match pc.max_lifetime_secs {
            0 => VERCEL_SESSION_CEILING_SECS,
            lifetime => lifetime.min(VERCEL_SESSION_CEILING_SECS),
        };
        let deadline = if EnvProviderKind::of(&pc.provider) == EnvProviderKind::Vercel
            && pc.job_attempt_deadline_secs == 0
        {
            deadline.min(ceiling.saturating_sub(transfer.saturating_add(VERCEL_SANDBOX_SLACK_SECS)))
        } else {
            deadline
        };
        (deadline, transfer)
    }

    /// Semantic checks: a selected runner must be a configured Sprites, Vercel,
    /// or SSH env, so a typo fails at `config validate` and not at the first job;
    /// and the attempt budgets must respect their floors and the vendor ceiling.
    pub fn validate(&self, prefix: &str, cfg: &Config) -> Vec<String> {
        let mut errs = validate_runner(&self.runner, prefix, cfg);
        errs.extend(self.validate_budgets(prefix, cfg));
        errs
    }

    fn validate_budgets(&self, prefix: &str, cfg: &Config) -> Vec<String> {
        let mut errs = Vec::new();
        let mut floor = |key: String, value: u64, min: u64| {
            if value < min {
                errs.push(format!("{key}: {value} is below the {min}-second floor"));
            }
        };
        floor(
            format!("{prefix}.attempt_deadline_secs"),
            self.attempt_deadline_secs,
            MIN_ATTEMPT_DEADLINE_SECS,
        );
        floor(
            format!("{prefix}.transfer_budget_secs"),
            self.transfer_budget_secs,
            MIN_TRANSFER_BUDGET_SECS,
        );
        for (name, env) in &cfg.env {
            // 0 = inherit, so only a set override has a floor.
            let pc = &env.provider;
            if pc.job_attempt_deadline_secs != 0 {
                floor(
                    format!("env.{name}.provider.job_attempt_deadline_secs"),
                    pc.job_attempt_deadline_secs,
                    MIN_ATTEMPT_DEADLINE_SECS,
                );
            }
            if pc.job_transfer_budget_secs != 0 {
                floor(
                    format!("env.{name}.provider.job_transfer_budget_secs"),
                    pc.job_transfer_budget_secs,
                    MIN_TRANSFER_BUDGET_SECS,
                );
            }
        }
        errs.extend(
            cfg.env
                .iter()
                .filter(|(name, env)| self.is_job_env(name, env, cfg))
                .filter_map(|(name, env)| self.vercel_ceiling_error(name, env)),
        );
        errs
    }

    /// Whether the config makes this env a job runner: a global or per-project
    /// `runner` names it, or it sets a job budget of its own. An env used only
    /// for interactive work may keep a `max_lifetime_secs` no job would fit; the
    /// runner still refuses such a job at submit.
    fn is_job_env(&self, name: &str, env: &EnvConfig, cfg: &Config) -> bool {
        self.runner.trim() == name
            || self.attempt_deadline_secs != DEFAULT_ATTEMPT_DEADLINE_SECS
            || self.transfer_budget_secs != DEFAULT_TRANSFER_BUDGET_SECS
            || env.provider.job_attempt_deadline_secs != 0
            || env.provider.job_transfer_budget_secs != 0
            || cfg
                .workspace
                .values()
                .any(|ws| ws.jobs.runner.as_deref().map(str::trim) == Some(name))
    }

    /// A Vercel sandbox lives for transfer + deadline + teardown and is never
    /// extended, so the three must fit the session ceiling.
    fn vercel_ceiling_error(&self, name: &str, env: &EnvConfig) -> Option<String> {
        let pc = &env.provider;
        if EnvProviderKind::of(&pc.provider) != EnvProviderKind::Vercel {
            return None;
        }
        let (deadline, transfer) = self.attempt_budgets_secs(pc);
        let ceiling = match pc.max_lifetime_secs {
            0 => VERCEL_SESSION_CEILING_SECS,
            lifetime => lifetime.min(VERCEL_SESSION_CEILING_SECS),
        };
        let needed = deadline
            .saturating_add(transfer)
            .saturating_add(VERCEL_SANDBOX_SLACK_SECS);
        (needed > ceiling).then(|| {
            format!(
                "env.{name}.provider: job attempt deadline {deadline}s + transfer budget \
                 {transfer}s + {VERCEL_SANDBOX_SLACK_SECS}s teardown exceeds the Vercel session \
                 ceiling of {ceiling}s"
            )
        })
    }
}

fn validate_runner(runner: &str, prefix: &str, cfg: &Config) -> Vec<String> {
    let name = runner.trim();
    if name.is_empty() {
        return Vec::new();
    }
    let key = format!("{prefix}.runner");
    match cfg.env.get(name) {
        None => vec![format!("{key}: no [env.{name}] is configured")],
        Some(env) if usable_ssh_target(cfg, name, env) => Vec::new(),
        Some(env) if env.placement == crate::config::PlacementMode::Ssh => vec![format!(
            "{key}: [env.{name}] is an SSH placement without a usable SSH host"
        )],
        Some(env) => match EnvProviderKind::of(&env.provider.provider) {
            EnvProviderKind::Sprites | EnvProviderKind::Vercel => Vec::new(),
            _ => vec![format!(
                "{key}: [env.{name}] must use provider \"sprites\" or \"vercel\", \
                     or be an SSH placement with a host"
            )],
        },
    }
}

fn usable_ssh_target(cfg: &Config, name: &str, env: &EnvConfig) -> bool {
    if env.placement != crate::config::PlacementMode::Ssh {
        return false;
    }
    cfg.resolve_host_binding(name, env)
        .is_some_and(|binding| matches!(binding.reach, crate::host::Reach::Ssh(ssh) if !ssh.host.trim().is_empty()))
}

/// Trusted per-project refinement of `[jobs]` (`[workspace.<slug>.jobs]`, also
/// spelled `[project.<slug>.jobs]`). Repo-authored `.thegn.*` files have no
/// corresponding field: which provider account runs a project's builds, and at
/// whose expense, is an owner decision.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct JobsOverlay {
    /// This project's runner `[env.<name>]` (Sprites, Vercel, or SSH).
    /// Wins over the global `[jobs] runner` for this project only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    /// Automatic routing of a stock terminal agent's `cargo build` / `cargo
    /// test` through this project's runner (`"auto"`), or not (`"off"`, the
    /// default). Opt-in per project; there is no global spelling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

/// Whether a project's qualified build/test commands are routed automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RouteMode {
    /// Nothing is intercepted; `thegn job run` is the only way in.
    #[default]
    Off,
    /// The shell shim forwards qualified recipes to the project's runner.
    Auto,
}

impl RouteMode {
    /// Parse the config spelling; `None` for anything unknown.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "" | "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
        }
    }
}

impl JobsOverlay {
    pub fn is_empty(&self) -> bool {
        self.runner.is_none() && self.route.is_none()
    }

    /// Semantic checks, same rule as the global key for `runner`; `route` must
    /// be `"off"` or `"auto"`.
    pub fn validate(&self, prefix: &str, cfg: &Config) -> Vec<String> {
        let mut errs = validate_runner(self.runner.as_deref().unwrap_or_default(), prefix, cfg);
        if let Some(route) = self.route.as_deref()
            && RouteMode::parse(route).is_none()
        {
            errs.push(format!(
                "{prefix}.route: \"{route}\" is not valid; use \"off\" or \"auto\""
            ));
        }
        errs
    }
}

/// Where the effective runner for a project came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerSource {
    /// The project's trusted `[workspace.<slug>.jobs] runner`.
    Project,
    /// The global `[jobs] runner`.
    Global,
    /// Nothing selects a runner: the project stays local.
    Unset,
    /// The project's overlay block is ambiguous, so nothing applies (fail
    /// closed: the global runner is NOT used either).
    Refused(String),
}

/// The effective runner for one project and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerChoice {
    /// The selected `[env.<name>]`; empty when `source` is `Unset`/`Refused`.
    pub env: String,
    pub source: RunnerSource,
}

impl RunnerChoice {
    /// One-line reason for the route inspector.
    pub fn reason(&self) -> String {
        match &self.source {
            RunnerSource::Project => "project binding ([project.<slug>.jobs] runner)".into(),
            RunnerSource::Global => "global default ([jobs] runner)".into(),
            RunnerSource::Unset => {
                "no runner selected for this project: builds and tests stay local".into()
            }
            RunnerSource::Refused(why) => {
                format!("project overlay refused, nothing applies: {why}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, EnvProviderConfig};

    fn env(provider: &str) -> EnvConfig {
        EnvConfig {
            provider: EnvProviderConfig {
                api_version: None,
                provider: provider.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn defaults_to_no_runner_and_parses_the_key() {
        assert_eq!(Config::default().jobs.runner, "");
        let cfg: Config = toml::from_str("[jobs]\nrunner = \"ci-sprite\"\n").unwrap();
        assert_eq!(cfg.jobs.runner, "ci-sprite");
    }

    #[test]
    fn the_overlay_is_validated_like_the_global_key() {
        let mut cfg = Config::default();
        cfg.env.insert("fl".to_string(), env("fly"));
        let mut ssh = EnvConfig {
            placement: crate::config::PlacementMode::Ssh,
            ..Default::default()
        };
        ssh.ssh.host = "build-host-1".into();
        cfg.env.insert("builder".to_string(), ssh);
        assert!(JobsOverlay::default().validate("p.jobs", &cfg).is_empty());
        assert!(
            JobsOverlay {
                runner: Some("builder".into()),
                ..Default::default()
            }
            .validate("p.jobs", &cfg)
            .is_empty()
        );
        let bad = JobsOverlay {
            runner: Some("fl".into()),
            ..Default::default()
        };
        let errs = bad.validate("workspace.x.jobs", &cfg);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("workspace.x.jobs.runner"), "{errs:?}");
    }

    #[test]
    fn the_route_key_is_off_or_auto() {
        assert_eq!(RouteMode::parse("auto"), Some(RouteMode::Auto));
        assert_eq!(RouteMode::parse(" off "), Some(RouteMode::Off));
        assert_eq!(RouteMode::parse(""), Some(RouteMode::Off));
        assert_eq!(RouteMode::parse("always"), None);
        let cfg = Config::default();
        let ok = JobsOverlay {
            route: Some("auto".into()),
            ..Default::default()
        };
        assert!(ok.validate("p.jobs", &cfg).is_empty());
        assert!(!ok.is_empty());
        let bad = JobsOverlay {
            route: Some("sometimes".into()),
            ..Default::default()
        };
        let errs = bad.validate("project.x.jobs", &cfg);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("project.x.jobs.route"), "{errs:?}");
    }

    #[test]
    fn an_empty_runner_is_always_valid() {
        assert!(
            JobsConfig::default()
                .validate("jobs", &Config::default())
                .is_empty()
        );
    }

    #[test]
    fn the_runner_must_resolve_to_a_supported_runner() {
        let mut cfg = Config::default();
        cfg.env.insert("sp".to_string(), env("sprites"));
        cfg.env.insert("vx".to_string(), env("vercel"));
        cfg.env.insert("fl".to_string(), env("fly"));
        let mut ssh = EnvConfig {
            placement: crate::config::PlacementMode::Ssh,
            ..Default::default()
        };
        ssh.ssh.host = "build-host-1".into();
        cfg.env.insert("builder".to_string(), ssh);
        let jobs = |runner: &str| JobsConfig {
            runner: runner.into(),
            ..JobsConfig::default()
        };
        assert!(jobs("sp").validate("jobs", &cfg).is_empty());
        assert!(jobs("vx").validate("jobs", &cfg).is_empty());
        assert!(jobs("builder").validate("jobs", &cfg).is_empty());
        let wrong = jobs("fl").validate("jobs", &cfg);
        assert_eq!(wrong.len(), 1);
        assert!(wrong[0].contains("jobs.runner"), "{wrong:?}");
        let missing = jobs("nope").validate("jobs", &cfg);
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("no [env.nope]"), "{missing:?}");

        let mut named = EnvConfig {
            placement: crate::config::PlacementMode::Ssh,
            host: "not-ssh".into(),
            ..Default::default()
        };
        named.ssh.host = "inline@build-host-1".into();
        named.provider.provider = "sprites".into();
        cfg.env.insert("named".into(), named);
        cfg.host.insert(
            "not-ssh".into(),
            crate::host_config::HostConfig {
                reach: crate::host_config::HostReach::Cloud,
                cloud: crate::host_config::HostCloudConfig {
                    provider: "test-cloud".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert_eq!(jobs("named").validate("jobs", &cfg).len(), 1);
        cfg.env.insert(
            "missing-target".into(),
            EnvConfig {
                placement: crate::config::PlacementMode::Ssh,
                host: "missing-host".into(),
                ..Default::default()
            },
        );
        assert_eq!(jobs("missing-target").validate("jobs", &cfg).len(), 1);
        let mut named_host = crate::host_config::HostConfig::default();
        named_host.ssh.host = "build-host-1".into();
        cfg.host.insert("named-host".into(), named_host);
        cfg.env.insert(
            "named-target".into(),
            EnvConfig {
                placement: crate::config::PlacementMode::Ssh,
                host: "named-host".into(),
                ..Default::default()
            },
        );
        assert!(jobs("named-target").validate("jobs", &cfg).is_empty());
    }

    #[test]
    fn the_admission_wait_defaults_to_thirty_seconds_and_parses() {
        assert_eq!(JobsConfig::default().admission_timeout_secs, 30);
        let parsed: JobsConfig = toml::from_str("admission_timeout_secs = 5").unwrap();
        assert_eq!(parsed.admission_timeout_secs, 5);
        assert!(parsed.runner.is_empty());
        let empty: JobsConfig = toml::from_str("").unwrap();
        assert_eq!(empty.admission_timeout_secs, 30);
    }

    #[test]
    fn jobs_budget_defaults_are_30_and_15_minutes() {
        let jobs = JobsConfig::default();
        assert_eq!(jobs.attempt_deadline_secs, 1800);
        assert_eq!(jobs.transfer_budget_secs, 900);
        let empty: JobsConfig = toml::from_str("").unwrap();
        assert_eq!(
            empty.attempt_budgets_secs(&EnvProviderConfig::default()),
            (1800, 900)
        );
    }

    #[test]
    fn env_provider_job_budget_overrides_jobs_defaults() {
        let cfg: Config = toml::from_str(
            "[jobs]\nattempt_deadline_secs = 1200\n\
             [env.a.provider]\nprovider = \"sprites\"\njob_attempt_deadline_secs = 600\n\
             [env.b.provider]\nprovider = \"vercel\"\n\
             [env.c.provider]\nprovider = \"vercel\"\njob_transfer_budget_secs = 120\n",
        )
        .unwrap();
        let budgets = |name: &str| cfg.jobs.attempt_budgets_secs(&cfg.env[name].provider);
        assert_eq!(budgets("a"), (600, 900));
        assert_eq!(budgets("b"), (1200, 900));
        assert_eq!(budgets("c"), (1200, 120));
    }

    #[test]
    fn jobs_budget_below_floor_is_refused() {
        let has = |body: &str, want: &str| {
            let errs = crate::config::validate_str(body);
            assert_eq!(
                errs.iter().filter(|error| error.contains(want)).count(),
                1,
                "{want}: {errs:?}"
            );
        };
        has(
            "[jobs]\nattempt_deadline_secs = 10\n",
            "jobs.attempt_deadline_secs: 10 is below the 60-second floor",
        );
        has(
            "[jobs]\ntransfer_budget_secs = 0\n",
            "jobs.transfer_budget_secs: 0 is below the 30-second floor",
        );
        let env = "[env.ci]\nplacement = \"provider\"\n[env.ci.provider]\nprovider = \"sprites\"\n";
        has(
            &format!("{env}job_attempt_deadline_secs = 59\n"),
            "env.ci.provider.job_attempt_deadline_secs: 59 is below the 60-second floor",
        );
        has(
            &format!("{env}job_transfer_budget_secs = 29\n"),
            "env.ci.provider.job_transfer_budget_secs: 29 is below the 30-second floor",
        );
        let ok = crate::config::validate_str(&format!(
            "[jobs]\nattempt_deadline_secs = 60\ntransfer_budget_secs = 30\n\
             {env}job_attempt_deadline_secs = 0\njob_transfer_budget_secs = 30\n"
        ));
        assert!(ok.is_empty(), "{ok:?}");
    }

    #[test]
    fn a_bad_runner_does_not_hide_a_bad_budget() {
        let jobs = JobsConfig {
            runner: "nope".into(),
            attempt_deadline_secs: 1,
            ..JobsConfig::default()
        };
        let errs = jobs.validate("jobs", &Config::default());
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert!(errs[0].contains("no [env.nope]"), "{errs:?}");
        assert!(errs[1].contains("60-second floor"), "{errs:?}");
    }

    #[test]
    fn vercel_job_budget_over_session_ceiling_is_refused() {
        let ceiling_errs = |cfg: &Config| -> Vec<String> { cfg.jobs.validate("jobs", cfg) };
        let mut cfg = Config::default();
        cfg.env.insert("vx".into(), env("vercel"));
        cfg.jobs.runner = "vx".into();
        assert!(ceiling_errs(&cfg).is_empty(), "the defaults fit five hours");

        let provider = |cfg: &mut Config, deadline, lifetime| {
            let pc = &mut cfg.env.get_mut("vx").unwrap().provider;
            pc.job_attempt_deadline_secs = deadline;
            pc.max_lifetime_secs = lifetime;
        };
        provider(&mut cfg, 18_000, 0);
        assert_eq!(
            ceiling_errs(&cfg),
            [
                "env.vx.provider: job attempt deadline 18000s + transfer budget 900s + 300s \
              teardown exceeds the Vercel session ceiling of 18000s"
            ]
        );
        // Exactly the ceiling fits; one second more does not. A lifetime above
        // the plan maximum does not raise it.
        provider(&mut cfg, 16_800, 86_400);
        assert!(ceiling_errs(&cfg).is_empty());
        provider(&mut cfg, 16_801, 86_400);
        assert_eq!(ceiling_errs(&cfg).len(), 1);
        // A shorter lifetime lowers it. An inherited deadline is clamped to fit
        // (see `inherited_deadline_is_clamped_to_a_shorter_vercel_lifetime`); an
        // explicit one is refused.
        provider(&mut cfg, 0, 1800);
        assert!(ceiling_errs(&cfg).is_empty());
        provider(&mut cfg, 601, 1800);
        let errs = ceiling_errs(&cfg);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].ends_with("session ceiling of 1800s"), "{errs:?}");
        // Overflow saturates into a refusal.
        provider(&mut cfg, u64::MAX, 0);
        assert_eq!(ceiling_errs(&cfg).len(), 1);
    }

    #[test]
    fn the_vercel_ceiling_binds_only_envs_that_run_jobs() {
        let mut cfg = Config::default();
        let mut hobby = env("vercel");
        // Too short for the transfer budget and teardown alone, so not even a
        // clamped deadline makes a job fit.
        hobby.provider.max_lifetime_secs = 1100;
        cfg.env.insert("vx".into(), hobby);
        // An interactive-only env with that cap was valid before the budgets
        // existed and stays valid.
        assert!(cfg.jobs.validate("jobs", &cfg).is_empty());
        // A project binding makes it a job env, reported once.
        let mut ws = crate::config::WorkspaceConfig::default();
        ws.jobs.runner = Some(" vx ".into());
        cfg.workspace.insert("demo".into(), ws);
        assert_eq!(cfg.jobs.validate("jobs", &cfg).len(), 1);
        assert!(
            cfg.workspace["demo"]
                .jobs
                .validate("project.demo.jobs", &cfg)
                .is_empty()
        );
        // The same budgets are fine on a Sprite, which has no session ceiling.
        cfg.env.get_mut("vx").unwrap().provider.provider = "sprites".into();
        assert!(cfg.jobs.validate("jobs", &cfg).is_empty());
    }

    #[test]
    fn inherited_deadline_is_clamped_to_a_shorter_vercel_lifetime() {
        let mut cfg = Config::default();
        cfg.env.insert("vx".into(), env("vercel"));
        cfg.env.get_mut("vx").unwrap().provider.max_lifetime_secs = 2700;
        let pc = &cfg.env["vx"].provider;
        assert_eq!(cfg.jobs.attempt_budgets_secs(pc), (1500, 900));
        assert!(cfg.jobs.validate("jobs", &cfg).is_empty());

        cfg.env
            .get_mut("vx")
            .unwrap()
            .provider
            .job_attempt_deadline_secs = 1200;
        assert_eq!(
            cfg.jobs.attempt_budgets_secs(&cfg.env["vx"].provider),
            (1200, 900)
        );
        assert!(cfg.jobs.validate("jobs", &cfg).is_empty());
    }

    #[test]
    fn impossible_global_budget_is_checked_for_runner_flag_selectable_vercel_envs() {
        let mut cfg = Config::default();
        cfg.env.insert("vx".into(), env("vercel"));
        cfg.jobs.transfer_budget_secs = 18_000;
        let errs = cfg.jobs.validate("jobs", &cfg);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].contains("transfer budget 18000s"), "{errs:?}");
    }
}
