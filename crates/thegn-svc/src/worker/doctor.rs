//! The worker doctor framework (THE-2881). Every agent-only environment gets
//! the same shared rows, read from the ledger and `[workers]`, plus whatever
//! its provider reports through [`WorkerProvider::doctor`] for the three
//! provider-owned checks (credential, reachability, version).
//!
//! Network work is bounded: the provider hook and the inventory listing each
//! run under the caller's timeout, concurrently, and a timeout or error is a
//! `warn` row, never a failed doctor run. A provider that cannot list or check
//! anything still gets every shared row offline.
//!
//! [`WorkerProvider::doctor`]: super::WorkerProvider::doctor

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thegn_core::config_workers::{WorkerRoute, WorkersConfig};
use thegn_core::db_workers::CloudWorkerRow;
use thegn_core::worker::{BillingClass, WorkerCaps};

use super::status::{holds_slot, is_unresolved_intent};
use super::{ProviderRef, WorkerOpError, WorkerRuntime, verb};

/// How a row reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DoctorLevel {
    Ok,
    /// Nothing was checked (the provider has no such check).
    Info,
    Warn,
    Fail,
}

impl DoctorLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One doctor row. `check` is a stable dotted name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorRow {
    pub check: String,
    pub level: DoctorLevel,
    pub detail: String,
}

impl DoctorRow {
    pub fn new(check: impl Into<String>, level: DoctorLevel, detail: impl Into<String>) -> Self {
        Self {
            check: check.into(),
            level,
            detail: detail.into(),
        }
    }
}

/// The checks a provider owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderCheck {
    Credential,
    Reachability,
    Version,
}

impl ProviderCheck {
    pub const ALL: [Self; 3] = [Self::Credential, Self::Reachability, Self::Version];

    /// The row name, `provider.<check>`.
    pub const fn row_name(self) -> &'static str {
        match self {
            Self::Credential => "provider.credential",
            Self::Reachability => "provider.reachability",
            Self::Version => "provider.version",
        }
    }
}

/// What a provider reports for one of its checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCheckRow {
    pub check: ProviderCheck,
    pub level: DoctorLevel,
    /// Fixed text the provider writes (never a credential value or response body).
    pub detail: String,
}

/// Default bound for every doctor network call.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest provider detail a row keeps.
const MAX_DETAIL_CHARS: usize = 200;

/// Everything the shared rows are computed from, so they are table-testable.
#[derive(Debug, Clone)]
pub struct SharedInputs<'a> {
    /// This environment's rows.
    pub rows: &'a [CloudWorkerRow],
    /// Every provider's rows: slots are a global `[workers] max_active` budget.
    pub all_rows: &'a [CloudWorkerRow],
    /// `None` when the provider cannot list workers; else the unrecorded
    /// provider workers or why the listing is unavailable.
    pub unrecorded: Option<Result<usize, String>>,
    /// Whether the provider returned a complete inventory listing.
    pub inventory_complete: Option<bool>,
    pub workers: &'a WorkersConfig,
    pub billing: BillingClass,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The rows every agent-only provider shares.
pub fn shared_rows(input: &SharedInputs<'_>) -> Vec<DoctorRow> {
    let mut out = Vec::new();

    let intents: Vec<&str> = input
        .rows
        .iter()
        .filter(|row| is_unresolved_intent(row))
        .map(|row| row.id.as_str())
        .collect();
    out.push(if intents.is_empty() {
        DoctorRow::new(
            "ledger.intents",
            DoctorLevel::Ok,
            "no unresolved create intents",
        )
    } else {
        DoctorRow::new(
            "ledger.intents",
            DoctorLevel::Warn,
            format!(
                "{} awaiting reconcile: {}",
                plural(intents.len(), "create", "creates"),
                intents.join(", ")
            ),
        )
    });

    out.push(match &input.unrecorded {
        None => DoctorRow::new(
            "ledger.orphans",
            DoctorLevel::Info,
            "provider cannot list workers; orphans not checked",
        ),
        Some(Ok(0)) if input.inventory_complete == Some(false) => DoctorRow::new(
            "ledger.orphans",
            DoctorLevel::Warn,
            "inventory incomplete; 0 known provider workers without a ledger row",
        ),
        Some(Ok(0)) => DoctorRow::new(
            "ledger.orphans",
            DoctorLevel::Ok,
            "no provider workers without a ledger row",
        ),
        Some(Ok(n)) if input.inventory_complete == Some(false) => DoctorRow::new(
            "ledger.orphans",
            DoctorLevel::Warn,
            format!("inventory incomplete; {n} known provider workers without a ledger row"),
        ),
        Some(Ok(n)) => DoctorRow::new(
            "ledger.orphans",
            DoctorLevel::Warn,
            format!(
                "{} without a ledger row (never touched; list with `thegn env reap --workers --unrecorded`)",
                plural(*n, "provider worker", "provider workers")
            ),
        ),
        Some(Err(reason)) => DoctorRow::new(
            "ledger.orphans",
            DoctorLevel::Warn,
            format!("inventory unavailable: {reason}"),
        ),
    });

    let in_use = input.all_rows.iter().filter(|row| holds_slot(row)).count();
    let max = input.workers.max_active;
    out.push(if max == 0 {
        DoctorRow::new(
            "slots",
            DoctorLevel::Warn,
            format!("{in_use} in use; max_active = 0 refuses every dispatch"),
        )
    } else if in_use >= max {
        DoctorRow::new(
            "slots",
            DoctorLevel::Warn,
            format!("{in_use} of {max} in use; new dispatches wait for a free slot"),
        )
    } else {
        DoctorRow::new(
            "slots",
            DoctorLevel::Ok,
            format!("{in_use} of {max} in use"),
        )
    });

    let route = input.workers.route.as_str();
    let billing = match input.billing {
        BillingClass::Included => "included",
        BillingClass::Metered => "metered",
    };
    let summary = format!("route = {route}; provider billing is {billing}");
    out.push(match input.billing {
        BillingClass::Metered if !input.workers.allow_metered => DoctorRow::new(
            "routing",
            DoctorLevel::Warn,
            format!("{summary}; allow_metered = false refuses it"),
        ),
        BillingClass::Metered if input.workers.route == WorkerRoute::Included => DoctorRow::new(
            "routing",
            DoctorLevel::Warn,
            format!("{summary}; route = included never selects it"),
        ),
        BillingClass::Included if input.workers.route == WorkerRoute::Metered => DoctorRow::new(
            "routing",
            DoctorLevel::Warn,
            format!("{summary}; route = metered never selects it"),
        ),
        _ => DoctorRow::new("routing", DoctorLevel::Ok, summary),
    });

    let daily = input.workers.metered_daily_usd;
    out.push(if !input.workers.allow_metered {
        DoctorRow::new(
            "allow_metered",
            DoctorLevel::Ok,
            "allow_metered = false; metered providers are refused",
        )
    } else if daily <= 0.0 {
        DoctorRow::new(
            "allow_metered",
            DoctorLevel::Warn,
            "allow_metered = true but metered_daily_usd = 0 disables metered spend",
        )
    } else {
        DoctorRow::new(
            "allow_metered",
            DoctorLevel::Ok,
            format!("allow_metered = true; metered_daily_usd = {daily:.2}"),
        )
    });
    out
}

/// Keep provider-written detail to one short printable line.
fn clean_detail(detail: &str) -> String {
    let mut out: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_DETAIL_CHARS)
        .collect();
    if detail.chars().count() > MAX_DETAIL_CHARS {
        out.push('…');
    }
    out
}

/// Turn the provider hook's answer into exactly one row per [`ProviderCheck`].
pub fn provider_rows(answer: Result<Vec<ProviderCheckRow>, String>) -> Vec<DoctorRow> {
    match answer {
        Err(reason) => ProviderCheck::ALL
            .iter()
            .map(|check| {
                DoctorRow::new(
                    check.row_name(),
                    DoctorLevel::Warn,
                    format!("provider checks unavailable: {reason}"),
                )
            })
            .collect(),
        Ok(rows) => ProviderCheck::ALL
            .iter()
            .map(|check| {
                rows.iter().find(|row| row.check == *check).map_or_else(
                    || {
                        DoctorRow::new(
                            check.row_name(),
                            DoctorLevel::Info,
                            "not checked by this provider",
                        )
                    },
                    |row| DoctorRow::new(check.row_name(), row.level, clean_detail(&row.detail)),
                )
            })
            .collect(),
    }
}

fn timeout_reason(timeout: Duration) -> String {
    format!("timed out after {}s", timeout.as_secs().max(1))
}

impl WorkerRuntime {
    /// Remote workers this provider lists that no ledger row (of this scope)
    /// records. Read-only: nothing is bound, failed or cancelled.
    pub async fn unrecorded(&self) -> Result<Vec<ProviderRef>, WorkerOpError> {
        self.require(WorkerCaps::INVENTORY, verb::INVENTORY)?;
        let inventory = self
            .call(
                super::observe::NO_WORKER,
                verb::INVENTORY,
                0,
                self.provider.inventory(),
            )
            .await?;
        // Read the ledger after the listing: a create records its intent
        // before the provider call, so a worker being created is already here.
        let rows = self.ledger.list(Some(self.provider.provider())).await?;
        Ok(self.unrecorded_in(&rows, &inventory))
    }

    /// Every doctor row for this runtime's environment. Never fails: ledger,
    /// listing and provider problems become rows.
    pub async fn doctor_rows(&self, workers: &WorkersConfig, timeout: Duration) -> Vec<DoctorRow> {
        let provider = self.provider.provider().to_string();
        let can_list = self.provider.caps().contains(WorkerCaps::INVENTORY);
        let listing = async {
            if !can_list {
                return None;
            }
            let started = std::time::Instant::now();
            Some(
                match tokio::time::timeout(timeout, async {
                    self.require(WorkerCaps::INVENTORY, verb::INVENTORY)?;
                    let inventory = self
                        .call(
                            super::observe::NO_WORKER,
                            verb::INVENTORY,
                            0,
                            self.provider.inventory(),
                        )
                        .await?;
                    let rows = self.ledger.list(Some(self.provider.provider())).await?;
                    Ok::<_, super::WorkerOpError>((
                        self.unrecorded_in(&rows, &inventory).len(),
                        inventory.complete,
                    ))
                })
                .await
                {
                    Ok(Ok((count, complete))) => (Ok(count), Some(complete)),
                    Ok(Err(error)) => (Err(error.safe_summary().to_string()), None),
                    Err(_) => {
                        super::observe::timed_out(
                            self.provider.provider(),
                            super::observe::NO_WORKER,
                            verb::INVENTORY,
                            0,
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        );
                        (Err(timeout_reason(timeout)), None)
                    }
                },
            )
        };
        let hook = async {
            let started = std::time::Instant::now();
            match tokio::time::timeout(
                timeout,
                self.call(
                    super::observe::NO_WORKER,
                    verb::DOCTOR,
                    0,
                    self.provider.doctor(),
                ),
            )
            .await
            {
                Ok(Ok(rows)) => Ok(rows),
                Ok(Err(error)) => Err(error.safe_summary().to_string()),
                Err(_) => {
                    super::observe::timed_out(
                        self.provider.provider(),
                        super::observe::NO_WORKER,
                        verb::DOCTOR,
                        0,
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    );
                    Err(timeout_reason(timeout))
                }
            }
        };
        let (listing, hook) = tokio::join!(listing, hook);
        let (unrecorded, inventory_complete) = listing
            .map(|(result, complete)| (Some(result), complete))
            .unwrap_or((None, None));
        let all_rows = match self.ledger.list(None).await {
            Ok(rows) => rows,
            Err(_) => {
                let mut out = vec![DoctorRow::new(
                    "ledger",
                    DoctorLevel::Fail,
                    "worker ledger unreadable",
                )];
                out.extend(provider_rows(hook));
                return out;
            }
        };
        let rows: Vec<CloudWorkerRow> = all_rows
            .iter()
            .filter(|row| row.provider == provider && self.in_scope(row))
            .cloned()
            .collect();
        let mut out = shared_rows(&SharedInputs {
            rows: &rows,
            all_rows: &all_rows,
            unrecorded,
            inventory_complete,
            workers,
            billing: self.provider.billing_class(),
        });
        out.extend(provider_rows(hook));
        out
    }
}
