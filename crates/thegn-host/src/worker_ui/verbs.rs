//! Worker verbs: what the operator can do to a worker from the pane, the row
//! actions and the inbox, and why a verb is disabled.
//!
//! Capability gates mirror `thegn_svc::worker::WorkerRuntime`, which refuses
//! an unsupported verb before any provider call; the UI checks the same bits
//! first so a disabled verb says why instead of failing after a round trip.

use thegn_core::worker::{WorkerCaps, WorkerState};

use super::chip::WorkerChip;
use super::row::WorkerRowView;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WorkerVerb {
    Send,
    Interrupt,
    Approve,
    Collect,
    Cancel,
    RaiseBudget,
    OpenOnProvider,
}

impl WorkerVerb {
    pub(crate) const ALL: [Self; 7] = [
        Self::Send,
        Self::Interrupt,
        Self::Approve,
        Self::Collect,
        Self::Cancel,
        Self::RaiseBudget,
        Self::OpenOnProvider,
    ];

    /// Row-action menu order.
    pub(crate) const ROW_ACTIONS: [Self; 4] = [
        Self::Collect,
        Self::Cancel,
        Self::RaiseBudget,
        Self::OpenOnProvider,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Interrupt => "interrupt",
            Self::Approve => "approve",
            Self::Collect => "collect",
            Self::Cancel => "cancel",
            Self::RaiseBudget => "raise budget",
            Self::OpenOnProvider => "open on provider",
        }
    }

    /// The capability bit the provider must advertise, if any.
    const fn required_cap(self) -> Option<WorkerCaps> {
        match self {
            Self::Send => Some(WorkerCaps::SEND_MESSAGE),
            Self::Interrupt => Some(WorkerCaps::INTERRUPT),
            Self::Approve => Some(WorkerCaps::APPROVE),
            Self::Collect => Some(WorkerCaps::RESULTS),
            Self::Cancel => Some(WorkerCaps::CANCEL),
            Self::RaiseBudget => Some(WorkerCaps::RAISE_BUDGET),
            Self::OpenOnProvider => None,
        }
    }
}

/// Whether a verb can run now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Availability {
    Enabled,
    /// Disabled, with the reason shown in place of the action.
    Disabled(&'static str),
}

impl Availability {
    pub(crate) const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// Availability of `verb` for the worker on `row`.
pub(crate) fn availability(verb: WorkerVerb, row: &WorkerRowView) -> Availability {
    use Availability::{Disabled, Enabled};
    if let Some(cap) = verb.required_cap()
        && !row.caps.contains(cap)
    {
        return Disabled(match verb {
            WorkerVerb::Send => "provider does not accept messages",
            WorkerVerb::Interrupt => "provider cannot interrupt a worker",
            WorkerVerb::Approve => "provider has no approvals",
            WorkerVerb::Collect => "provider returns no results",
            WorkerVerb::RaiseBudget => "provider cannot raise a worker budget",
            _ => "provider cannot cancel a worker",
        });
    }
    let live = row.state.is_some_and(|s| !s.is_terminal());
    match verb {
        WorkerVerb::OpenOnProvider if row.web_url.is_none() => {
            Disabled("provider has no web page for this worker")
        }
        WorkerVerb::OpenOnProvider => Enabled,
        _ if row.state.is_none() => Disabled("worker state is unknown"),
        WorkerVerb::Send | WorkerVerb::Interrupt | WorkerVerb::Cancel if !live => {
            Disabled("worker has finished")
        }
        WorkerVerb::Interrupt if row.chip == WorkerChip::Idle => Disabled("worker is idle"),
        WorkerVerb::Approve if row.chip != WorkerChip::WaitingApproval => {
            Disabled("no approval is waiting")
        }
        WorkerVerb::Collect if row.state != Some(WorkerState::Completed) => {
            Disabled("worker has not completed")
        }
        WorkerVerb::Collect if row.chip != WorkerChip::ResultWaiting => {
            Disabled("result already collected")
        }
        WorkerVerb::RaiseBudget if row.budget_usd.is_none() => Disabled("worker has no budget"),
        WorkerVerb::RaiseBudget if !live && row.chip != WorkerChip::PausedBudget => {
            Disabled("worker has finished")
        }
        _ => Enabled,
    }
}

/// A verb the operator invoked, ready for the worker runtime. Each maps to
/// one `WorkerRuntime` call (or, for `OpenUrl`, the host's URL opener).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum WorkerCommand {
    Send {
        worker: String,
        message: String,
    },
    Interrupt {
        worker: String,
    },
    Approve {
        worker: String,
        request_id: String,
        allow: bool,
    },
    Collect {
        worker: String,
    },
    Cancel {
        worker: String,
    },
    RaiseBudget {
        worker: String,
        budget_usd: f64,
    },
    OpenUrl {
        url: String,
    },
}

impl WorkerCommand {
    /// The capability-catalog name the command is authorized as.
    /// `workers.approve` is operator-only: it is never an MCP tool or a plugin
    /// host call, and this UI is an operator surface.
    pub(crate) const fn capability(&self) -> Option<&'static str> {
        match self {
            Self::Send { .. } => Some("workers.send"),
            Self::Interrupt { .. } => Some("workers.interrupt"),
            Self::Approve { .. } => Some("workers.approve"),
            Self::Collect { .. } => Some("workers.collect"),
            Self::Cancel { .. } => Some("workers.cancel"),
            Self::RaiseBudget { .. } => Some("workers.budget"),
            Self::OpenUrl { .. } => None,
        }
    }
}

/// The amount "raise budget" offers: double the budget, or the spend plus
/// the old budget when the worker already overran it.
pub(crate) fn raised_budget(row: &WorkerRowView) -> Option<f64> {
    row.budget_usd
        .map(|budget| (budget * 2.0).max(row.spend_usd + budget))
}

/// Build the command for a row action, or the reason it is disabled.
pub(crate) fn row_action(
    verb: WorkerVerb,
    row: &WorkerRowView,
) -> Result<WorkerCommand, &'static str> {
    if let Availability::Disabled(reason) = availability(verb, row) {
        return Err(reason);
    }
    let worker = row.id.clone();
    Ok(match verb {
        WorkerVerb::Collect => WorkerCommand::Collect { worker },
        WorkerVerb::Cancel => WorkerCommand::Cancel { worker },
        WorkerVerb::Interrupt => WorkerCommand::Interrupt { worker },
        WorkerVerb::RaiseBudget => WorkerCommand::RaiseBudget {
            worker,
            budget_usd: raised_budget(row).ok_or("worker has no budget")?,
        },
        WorkerVerb::OpenOnProvider => WorkerCommand::OpenUrl {
            url: row
                .web_url
                .clone()
                .ok_or("provider has no web page for this worker")?,
        },
        WorkerVerb::Send | WorkerVerb::Approve => {
            return Err("use the input line or the inbox for this verb");
        }
    })
}
