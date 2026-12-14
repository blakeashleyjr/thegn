//! Worker rows for the sidebar and the fleet view.

use thegn_core::db_workers::CloudWorkerRow;
use thegn_core::worker::{WorkerCaps, WorkerState};

use super::chip::{WorkerChip, WorkerFacts, note_is_budget_stop};
use super::text;

/// The result badge at the end of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultBadge {
    /// Completed with a result not yet collected.
    Ready,
    /// The result was collected.
    Collected,
    /// The worker was cancelled; there is no result.
    Cancelled,
}

impl ResultBadge {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Ready => "[result]",
            Self::Collected => "[collected]",
            Self::Cancelled => "[cancelled]",
        }
    }
}

/// Everything a worker row shows. Built from the ledger row; the model, the
/// budget and the web URL come from the spawn request and the provider.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WorkerRowView {
    pub id: String,
    pub provider: String,
    pub model: Option<String>,
    pub chip: WorkerChip,
    pub spend_usd: f64,
    pub budget_usd: Option<f64>,
    pub badge: Option<ResultBadge>,
    /// The provider's page for this worker ("Open on provider").
    pub web_url: Option<String>,
    pub caps: WorkerCaps,
    pub state: Option<WorkerState>,
}

/// Per-row inputs the ledger row does not carry.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct RowExtras {
    pub model: Option<String>,
    pub budget_usd: Option<f64>,
    pub web_url: Option<String>,
    pub retrying: bool,
    pub awaiting_input: bool,
}

impl WorkerRowView {
    pub(crate) fn from_ledger(row: &CloudWorkerRow, caps: WorkerCaps, extras: RowExtras) -> Self {
        // A row that never got a provider reference and is not terminal is a
        // create whose outcome is still being reconciled: its state is unknown.
        let state = if row.provider_ref.is_none() && !row.state.is_terminal() {
            None
        } else {
            Some(row.state)
        };
        let facts = WorkerFacts {
            state,
            waiting_approval: row.waiting_approval,
            collected: row.collected,
            has_results: caps.contains(WorkerCaps::RESULTS),
            budget_paused: note_is_budget_stop(row.note.as_deref()),
            retrying: extras.retrying,
            awaiting_input: extras.awaiting_input,
        };
        let badge = match row.state {
            WorkerState::Completed if row.collected => Some(ResultBadge::Collected),
            WorkerState::Completed if facts.has_results => Some(ResultBadge::Ready),
            WorkerState::Cancelled => Some(ResultBadge::Cancelled),
            _ => None,
        };
        Self {
            id: row.id.clone(),
            provider: text::redact(&row.provider),
            model: extras.model.as_deref().map(text::redact),
            chip: facts.chip(),
            spend_usd: row.cost_usd,
            budget_usd: extras.budget_usd,
            badge,
            web_url: extras.web_url,
            caps,
            state,
        }
    }

    /// `provider/model`, or the provider alone when no model was requested.
    pub(crate) fn who(&self) -> String {
        match self.model.as_deref() {
            Some(model) if !model.is_empty() => format!("{}/{model}", self.provider),
            _ => self.provider.clone(),
        }
    }

    /// `$spent` or `$spent/$budget`.
    pub(crate) fn spend(&self) -> String {
        match self.budget_usd {
            Some(budget) => format!("{}/{}", text::usd(self.spend_usd), text::usd(budget)),
            None => text::usd(self.spend_usd),
        }
    }

    /// One sidebar row of exactly `cols` cells: identity on the left; chip,
    /// spend and badge on the right (kept whole while the identity shrinks).
    pub(crate) fn sidebar_line(&self, cols: usize) -> String {
        let mut right = format!("{} {}", self.chip.label(), text::usd(self.spend_usd));
        if let Some(badge) = self.badge {
            right.push(' ');
            right.push_str(badge.label());
        }
        text::spread(&self.who(), &right, cols)
    }

    /// One fleet-view row of exactly `cols` cells, in the fleet column order:
    /// id, provider, model, state, spend, result.
    pub(crate) fn fleet_line(&self, cols: usize) -> String {
        let badge = self.badge.map_or("", ResultBadge::label);
        let badge_width = text::width(badge);
        let fixed = FLEET_STATE + FLEET_SPEND + badge_width + 5;
        let mut id_width = FLEET_ID;
        let mut provider_width = FLEET_PROVIDER;
        let mut model_width = FLEET_MODEL;
        let mut excess = id_width + provider_width + model_width + fixed;
        while excess > cols && model_width > 8 {
            model_width -= 1;
            excess -= 1;
        }
        while excess > cols && provider_width > 8 {
            provider_width -= 1;
            excess -= 1;
        }
        while excess > cols && id_width > 6 {
            id_width -= 1;
            excess -= 1;
        }
        let row = format!(
            "{} {} {} {} {} {}",
            text::fit(&self.id, id_width),
            text::fit(&self.provider, provider_width),
            text::fit(self.model.as_deref().unwrap_or("-"), model_width),
            text::fit(self.chip.label(), FLEET_STATE),
            text::fit(&self.spend(), FLEET_SPEND),
            badge,
        );
        text::fit(row.trim_end(), cols)
    }
}

const FLEET_ID: usize = 12;
const FLEET_PROVIDER: usize = 12;
const FLEET_MODEL: usize = 16;
const FLEET_STATE: usize = 20;
const FLEET_SPEND: usize = 13;

/// The fleet header matching `WorkerRowView::fleet_line`.
pub(crate) fn fleet_header(cols: usize) -> String {
    let row = format!(
        "{} {} {} {} {} {}",
        text::fit("WORKER", FLEET_ID),
        text::fit("PROVIDER", FLEET_PROVIDER),
        text::fit("MODEL", FLEET_MODEL),
        text::fit("STATE", FLEET_STATE),
        text::fit("SPEND", FLEET_SPEND),
        "RESULT",
    );
    text::fit(&row, cols)
}
