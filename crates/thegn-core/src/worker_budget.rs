//! Cloud-worker spend and concurrency policy (THE-2879): pure admission
//! checks, the typed refusal, and the spend label. The ledger
//! (`db_workers`) applies these inside its admission transaction; the
//! service runtime enforces the per-worker cap while a worker runs.
//!
//! * A metered spawn must carry a positive, finite `budget_usd`. There is no
//!   "unlimited" default.
//! * Metered spend is refused once today's (UTC) metered total reaches
//!   `[workers] metered_daily_usd`; zero disables metered spend.
//! * Slots are leases: a worker holds one from admission until it reaches a
//!   terminal state. The global cap is `[workers] max_active`; an env may set
//!   a tighter `[env.<name>.provider] max_active`.

use std::fmt;

use crate::config_workers::WorkersConfig;
use crate::worker::{BillingClass, WorkerError};

/// Milliseconds in one UTC day.
pub const DAY_MS: i64 = 86_400_000;

/// A running worker whose last cost report is older than this shows its spend
/// as a lower bound (`≥ $x`): some providers report cost late.
pub const COST_STALE_MS: i64 = 5 * 60 * 1000;

/// UTC day number of an epoch-ms instant (days since 1970-01-01).
pub const fn utc_day(now_ms: i64) -> i64 {
    now_ms.div_euclid(DAY_MS)
}

/// The limits one runtime admits workers under.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerLimits {
    /// Global active-worker cap across every env (`[workers] max_active`).
    pub global_max_active: usize,
    /// This env's cap (`[env.<name>.provider] max_active`); `None` = only the
    /// global cap applies.
    pub env_max_active: Option<usize>,
    /// `[workers] allow_metered`.
    pub allow_metered: bool,
    /// `[workers] metered_daily_usd`; zero disables metered spend.
    pub metered_daily_usd: f64,
    /// `[workers] default_budget_usd`; `None` when no positive default is set.
    pub default_budget_usd: Option<f64>,
    /// `[workers] agents_may_raise_budget`: lets the MCP surface raise a
    /// worker budget. CLI and HTTP (write scope) always may.
    pub agents_may_raise_budget: bool,
}

impl WorkerLimits {
    /// No slot or daily cap. Budget validation still applies: a metered
    /// spawn without a budget is refused under every limit set.
    pub fn unlimited() -> Self {
        Self {
            global_max_active: usize::MAX,
            env_max_active: None,
            allow_metered: true,
            metered_daily_usd: f64::INFINITY,
            default_budget_usd: None,
            agents_may_raise_budget: false,
        }
    }

    /// The configured limits for one env. `env_max_active = 0` means the env
    /// sets no cap of its own.
    pub fn from_config(workers: &WorkersConfig, env_max_active: u32) -> Self {
        Self {
            global_max_active: workers.max_active,
            env_max_active: (env_max_active > 0).then_some(env_max_active as usize),
            allow_metered: workers.allow_metered,
            metered_daily_usd: workers.metered_daily_usd,
            default_budget_usd: (workers.default_budget_usd > 0.0)
                .then_some(workers.default_budget_usd),
            agents_may_raise_budget: workers.agents_may_raise_budget,
        }
    }
}

/// Which slot pool is full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotScope {
    Env(String),
    Global,
}

/// Why a worker was not admitted, or a budget not raised.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetRefusal {
    /// A metered spawn without a positive budget.
    MissingBudget,
    /// `budget_usd` (or a raise amount) is negative, zero or not finite.
    InvalidAmount,
    /// Metered work is disabled (`allow_metered = false` or a zero daily cap).
    MeteredDisabled,
    /// Today's metered spend has reached `metered_daily_usd`.
    DailyCapReached { spent_usd: f64, cap_usd: f64 },
    /// Every slot in `scope` is held; `holders` are the worker ids holding them.
    SlotsFull {
        scope: SlotScope,
        max: usize,
        holders: Vec<String>,
    },
    /// The caller may not raise budgets (MCP without `agents_may_raise_budget`).
    RaiseNotAllowed,
}

impl BudgetRefusal {
    pub const fn error(&self) -> WorkerError {
        match self {
            Self::SlotsFull { .. } => WorkerError::CapacityExhausted,
            Self::InvalidAmount => WorkerError::InvalidRequest,
            Self::RaiseNotAllowed => WorkerError::NotAuthorized,
            Self::MissingBudget | Self::MeteredDisabled | Self::DailyCapReached { .. } => {
                WorkerError::BudgetExceeded
            }
        }
    }
}

impl fmt::Display for BudgetRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingBudget => f.write_str(
                "metered worker needs a budget: pass --budget-usd or set default_budget_usd",
            ),
            Self::InvalidAmount => f.write_str("budget must be a positive amount in USD"),
            Self::MeteredDisabled => f.write_str(
                "metered workers are disabled: set [workers] allow_metered = true and a positive metered_daily_usd",
            ),
            Self::DailyCapReached { spent_usd, cap_usd } => write!(
                f,
                "metered daily cap reached: ${spent_usd:.2} of ${cap_usd:.2} spent today (UTC)"
            ),
            Self::SlotsFull {
                scope,
                max,
                holders,
            } => {
                let pool = match scope {
                    SlotScope::Env(env) => format!("env {env}"),
                    SlotScope::Global => "[workers]".to_string(),
                };
                write!(f, "{pool} max_active = {max} reached; slots held by ")?;
                if holders.is_empty() {
                    f.write_str("no recorded worker")
                } else {
                    f.write_str(&holders.join(", "))
                }
            }
            Self::RaiseNotAllowed => f.write_str(
                "agents may not raise worker budgets: set [workers] agents_may_raise_budget = true",
            ),
        }
    }
}

impl std::error::Error for BudgetRefusal {}

/// A positive, finite USD amount.
pub fn valid_amount(usd: f64) -> bool {
    usd.is_finite() && usd > 0.0
}

/// Check a spawn's budget and billing before any slot or provider call.
pub fn check_spawn_budget(
    billing: BillingClass,
    budget_usd: Option<f64>,
    limits: &WorkerLimits,
) -> Result<(), BudgetRefusal> {
    if let Some(budget) = budget_usd
        && !valid_amount(budget)
    {
        return Err(BudgetRefusal::InvalidAmount);
    }
    if billing == BillingClass::Metered {
        if budget_usd.is_none() {
            return Err(BudgetRefusal::MissingBudget);
        }
        if !limits.allow_metered || limits.metered_daily_usd <= 0.0 {
            return Err(BudgetRefusal::MeteredDisabled);
        }
    }
    Ok(())
}

/// Refuse a metered spawn once today's metered spend reached the cap.
pub fn check_daily_cap(
    billing: BillingClass,
    metered_today_usd: f64,
    limits: &WorkerLimits,
) -> Result<(), BudgetRefusal> {
    if billing == BillingClass::Metered && metered_today_usd >= limits.metered_daily_usd {
        return Err(BudgetRefusal::DailyCapReached {
            spent_usd: metered_today_usd,
            cap_usd: limits.metered_daily_usd,
        });
    }
    Ok(())
}

/// Refuse when the env or global pool is full, naming the holders.
/// `env_holders` and `all_holders` are the worker ids holding slots.
pub fn check_slots(
    env: &str,
    env_holders: &[String],
    all_holders: &[String],
    limits: &WorkerLimits,
) -> Result<(), BudgetRefusal> {
    if let Some(max) = limits.env_max_active
        && env_holders.len() >= max
    {
        return Err(BudgetRefusal::SlotsFull {
            scope: SlotScope::Env(env.to_string()),
            max,
            holders: env_holders.to_vec(),
        });
    }
    if all_holders.len() >= limits.global_max_active {
        return Err(BudgetRefusal::SlotsFull {
            scope: SlotScope::Global,
            max: limits.global_max_active,
            holders: all_holders.to_vec(),
        });
    }
    Ok(())
}

/// Whether reported spend reached the worker's cap. Equality is reached.
pub fn budget_reached(cost_usd: f64, budget_usd: Option<f64>) -> bool {
    budget_usd.is_some_and(|budget| cost_usd.is_finite() && cost_usd >= budget)
}

/// Where a budget raise came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaiseOrigin {
    Cli,
    Http,
    Mcp,
}

/// CLI and HTTP raises need write scope (checked by those surfaces); MCP
/// raises additionally need `agents_may_raise_budget`.
pub fn check_raise(
    origin: RaiseOrigin,
    amount_usd: f64,
    limits: &WorkerLimits,
) -> Result<(), BudgetRefusal> {
    if origin == RaiseOrigin::Mcp && !limits.agents_may_raise_budget {
        return Err(BudgetRefusal::RaiseNotAllowed);
    }
    if !valid_amount(amount_usd) {
        return Err(BudgetRefusal::InvalidAmount);
    }
    Ok(())
}

/// Worker spend for the top bar and alerts.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WorkerSpend {
    /// Every worker's spend recorded today (UTC).
    pub today_usd: f64,
    /// The metered part of `today_usd`, counted against `metered_daily_usd`.
    pub metered_today_usd: f64,
    /// A live worker's last cost report is older than [`COST_STALE_MS`] (or
    /// it never reported): the totals are a lower bound.
    pub stale: bool,
}

/// `$1.23`, or `≥ $1.23` when the reports are stale.
pub fn spend_label(usd: f64, stale: bool) -> String {
    let usd = if usd.is_finite() { usd.max(0.0) } else { 0.0 };
    if stale {
        format!("≥ ${usd:.2}")
    } else {
        format!("${usd:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> WorkerLimits {
        WorkerLimits {
            global_max_active: 2,
            env_max_active: Some(1),
            allow_metered: true,
            metered_daily_usd: 10.0,
            default_budget_usd: None,
            agents_may_raise_budget: false,
        }
    }

    #[test]
    fn metered_spawn_without_budget_is_refused_under_every_limit_set() {
        for limits in [limits(), WorkerLimits::unlimited()] {
            assert_eq!(
                check_spawn_budget(BillingClass::Metered, None, &limits),
                Err(BudgetRefusal::MissingBudget)
            );
            assert!(check_spawn_budget(BillingClass::Metered, Some(1.0), &limits).is_ok());
            assert!(check_spawn_budget(BillingClass::Included, None, &limits).is_ok());
        }
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                check_spawn_budget(BillingClass::Included, Some(bad), &limits()),
                Err(BudgetRefusal::InvalidAmount)
            );
        }
        let disabled = WorkerLimits {
            metered_daily_usd: 0.0,
            ..limits()
        };
        assert_eq!(
            check_spawn_budget(BillingClass::Metered, Some(1.0), &disabled),
            Err(BudgetRefusal::MeteredDisabled)
        );
        let not_allowed = WorkerLimits {
            allow_metered: false,
            ..limits()
        };
        assert_eq!(
            check_spawn_budget(BillingClass::Metered, Some(1.0), &not_allowed),
            Err(BudgetRefusal::MeteredDisabled)
        );
    }

    #[test]
    fn daily_cap_refuses_at_equality_and_ignores_included_work() {
        assert!(check_daily_cap(BillingClass::Metered, 9.99, &limits()).is_ok());
        assert_eq!(
            check_daily_cap(BillingClass::Metered, 10.0, &limits()),
            Err(BudgetRefusal::DailyCapReached {
                spent_usd: 10.0,
                cap_usd: 10.0
            })
        );
        assert!(check_daily_cap(BillingClass::Included, 50.0, &limits()).is_ok());
    }

    #[test]
    fn slot_refusal_names_the_holders_of_the_full_pool() {
        let held = vec!["wk-a".to_string()];
        let refusal = check_slots("build-host-1", &held, &held, &limits()).unwrap_err();
        assert_eq!(refusal.error(), WorkerError::CapacityExhausted);
        let text = refusal.to_string();
        assert!(text.contains("env build-host-1 max_active = 1"), "{text}");
        assert!(text.contains("wk-a"), "{text}");
        let all = vec!["wk-a".to_string(), "wk-b".to_string()];
        let refusal = check_slots("other", &[], &all, &limits()).unwrap_err();
        assert_eq!(
            refusal.to_string(),
            "[workers] max_active = 2 reached; slots held by wk-a, wk-b"
        );
        assert!(check_slots("other", &[], &held, &limits()).is_ok());
        let zero = WorkerLimits {
            global_max_active: 0,
            ..WorkerLimits::unlimited()
        };
        assert!(check_slots("x", &[], &[], &zero).is_err());
    }

    #[test]
    fn mcp_raise_needs_opt_in_and_every_raise_needs_a_positive_amount() {
        assert_eq!(
            check_raise(RaiseOrigin::Mcp, 1.0, &limits()),
            Err(BudgetRefusal::RaiseNotAllowed)
        );
        let opted = WorkerLimits {
            agents_may_raise_budget: true,
            ..limits()
        };
        assert!(check_raise(RaiseOrigin::Mcp, 1.0, &opted).is_ok());
        assert!(check_raise(RaiseOrigin::Cli, 1.0, &limits()).is_ok());
        assert!(check_raise(RaiseOrigin::Http, 1.0, &limits()).is_ok());
        assert_eq!(
            check_raise(RaiseOrigin::Cli, 0.0, &limits()),
            Err(BudgetRefusal::InvalidAmount)
        );
    }

    #[test]
    fn budget_reached_at_equality_only_with_a_budget() {
        assert!(budget_reached(2.0, Some(2.0)));
        assert!(!budget_reached(1.99, Some(2.0)));
        assert!(!budget_reached(100.0, None));
        assert!(!budget_reached(f64::NAN, Some(1.0)));
    }

    #[test]
    fn spend_label_marks_stale_reports_as_a_lower_bound() {
        assert_eq!(spend_label(1.234, false), "$1.23");
        assert_eq!(spend_label(1.234, true), "≥ $1.23");
        assert_eq!(spend_label(f64::NAN, false), "$0.00");
    }

    #[test]
    fn config_limits_treat_zero_env_cap_as_unset() {
        let workers = WorkersConfig {
            max_active: 3,
            ..Default::default()
        };
        let unset = WorkerLimits::from_config(&workers, 0);
        assert_eq!(unset.env_max_active, None);
        assert_eq!(unset.global_max_active, 3);
        assert_eq!(
            WorkerLimits::from_config(&workers, 2).env_max_active,
            Some(2)
        );
        assert_eq!(utc_day(DAY_MS - 1), 0);
        assert_eq!(utc_day(DAY_MS), 1);
    }
}
