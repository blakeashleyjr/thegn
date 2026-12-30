//! The Lead indicator's model (batch 180): what the right panel's pinned footer and the sidebar LEAD row show. Built from facts the hydration thread already reads; no I/O here. Never carries Lead-controlled free text: approval requests contribute only their validated issue and stage, runs only rule id, capability and outcome, logged control calls only capability, bounded resource name and outcome (never their refusal text or arguments).

use crate::approval_request::PendingApproval;
use crate::automation_budget::{BudgetUsage, Budgets};
use crate::store::{AutomationRunRow, LeadEventRow};

pub const LAST_MAX_CHARS: usize = 80;
pub const ERROR_MAX_CHARS: usize = 120;
pub const REQUEST_MAX_CHARS: usize = 48;
/// The store's crash guard for an unfinished run (store/automation.rs:110).
pub const HEADLESS_FLIGHT_SECS: i64 = 6 * 60 * 60;
/// Counts at or above this show as "99+".
pub const APPROVALS_CAP: u32 = 99;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeadState {
    NotStarted,
    Idle,
    Working,
    WaitingOnYou,
    Unknown,
    Error,
    /// `[lead]` is configured, but the stable channel clamped it off.
    Disabled,
}

impl LeadState {
    /// Every state a configured, enabled Lead can be in.
    pub const ALL: [LeadState; 6] = [
        LeadState::NotStarted,
        LeadState::Idle,
        LeadState::Working,
        LeadState::WaitingOnYou,
        LeadState::Unknown,
        LeadState::Error,
    ];

    pub fn token(self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::Idle => "idle",
            Self::Working => "working",
            Self::WaitingOnYou => "waiting_on_you",
            Self::Unknown => "unknown",
            Self::Error => "error",
            Self::Disabled => "disabled",
        }
    }

    pub fn from_token(token: &str) -> Self {
        match token {
            "not_started" => Self::NotStarted,
            "idle" => Self::Idle,
            "working" => Self::Working,
            "waiting_on_you" => Self::WaitingOnYou,
            "error" => Self::Error,
            "disabled" => Self::Disabled,
            _ => Self::Unknown,
        }
    }

    /// "not started", "idle", "working", "needs you", "unknown", "error",
    /// "off on stable".
    pub fn word(self) -> &'static str {
        match self {
            Self::NotStarted => "not started",
            Self::Idle => "idle",
            Self::Working => "working",
            Self::WaitingOnYou => "needs you",
            Self::Unknown => "unknown",
            Self::Error => "error",
            Self::Disabled => "off on stable",
        }
    }

    /// The state's own mark, distinct per state in every glyph tier.
    pub fn mark(self, g: &crate::termcaps::GlyphSet) -> &'static str {
        match self {
            Self::NotStarted => g.caret_closed,
            Self::Idle => g.dot_hollow,
            Self::Working => g.dot_filled,
            Self::WaitingOnYou => g.attention,
            Self::Unknown => g.sidebar_mode_hidden,
            Self::Error => g.cross,
            Self::Disabled => g.middot,
        }
    }
}

/// The not-started call to action, worded the same in the panel footer and the
/// sidebar row.
pub fn start_cta(chord: Option<&str>) -> String {
    match chord.filter(|c| !c.is_empty()) {
        Some(chord) => format!("{chord} to start"),
        None => "click to start".to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meter {
    pub used: u32,
    pub limit: u32,
}

impl Meter {
    /// Used divided by the limit, clamped to 0..=1; a zero limit is full.
    pub fn frac(&self) -> f32 {
        if self.limit == 0 {
            return 1.0;
        }
        (self.used as f32 / self.limit as f32).min(1.0)
    }

    /// Whether used has reached the limit.
    pub fn full(&self) -> bool {
        self.used >= self.limit
    }

    /// The compact used/limit representation.
    pub fn text(&self) -> String {
        format!("{}/{}", self.used, self.limit)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadBar {
    pub state: LeadState,
    /// The global automation kill switch is on (read OK and true). Shown beside
    /// the state, never instead of it.
    pub automations_paused: bool,
    pub tabs: u32,
    /// Pending approval requests; None means unreadable.
    pub approvals: Option<u32>,
    /// `<issue> <stage>` of the newest pending request.
    pub first_request: Option<String>,
    pub lanes: Option<Meter>,
    /// Occupied dispatch rows with nonempty session IDs from any launcher;
    /// None when usage is unreadable.
    pub all_lanes: Option<u32>,
    pub spawns: Option<Meter>,
    pub last: Option<String>,
    pub last_age: Option<String>,
    pub error: Option<String>,
}

impl LeadBar {
    /// The footer for a `[lead]` the stable channel clamped off (no `preview = true`).
    pub fn disabled() -> LeadBar {
        LeadBar {
            state: LeadState::Disabled,
            automations_paused: false,
            tabs: 0,
            approvals: Some(0),
            first_request: None,
            lanes: None,
            all_lanes: None,
            spawns: None,
            last: None,
            last_age: None,
            error: None,
        }
    }

    /// "1 approval", "2 approvals", "99+ approvals"; None for 0 or unreadable.
    pub fn approvals_text(&self) -> Option<String> {
        self.approvals
            .filter(|count| *count > 0)
            .map(|count| match count {
                1 => "1 approval".to_string(),
                99 => "99+ approvals".to_string(),
                count => format!("{count} approvals"),
            })
    }

    /// Compact count without the chip glyph; None for 0 or unreadable.
    pub fn approvals_short(&self) -> Option<String> {
        self.approvals.filter(|count| *count > 0).map(|count| {
            if count == 99 {
                "99+".to_string()
            } else {
                count.to_string()
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LeadInputs {
    pub started: bool,
    pub tabs: usize,
    pub launch_error: Option<String>,
    pub paused: Result<bool, String>,
    pub limits: Budgets,
    pub usage: Result<BudgetUsage, String>,
    pub pending: Result<Vec<PendingApproval>, String>,
    pub runs: Result<Vec<AutomationRunRow>, String>,
    /// Logged Lead control calls, newest first.
    pub events: Result<Vec<LeadEventRow>, String>,
    /// Seconds since a Lead pane's last unsolicited output.
    pub output_age_secs: Option<f64>,
    pub quiet_grace_secs: f64,
    pub now_secs: i64,
    pub run_bound_secs: i64,
}

pub const HEADLESS_GRACE_SECS: i64 = 60;

#[derive(Debug, Clone, PartialEq)]
pub struct LeadLocal {
    /// `[lead]` was clamped off by the stable channel: the bar is [`LeadBar::disabled`].
    pub disabled: bool,
    pub started: bool,
    pub tabs: usize,
    pub launch_error: Option<String>,
    pub output_age_secs: Option<f64>,
    pub quiet_grace_secs: f64,
}

pub struct LeadFacts {
    pub configured: bool,
    pub login: bool,
    pub listener: bool,
    pub paused: Result<bool, String>,
    pub limits: Budgets,
    pub usage: Result<BudgetUsage, String>,
    pub pending: Result<Vec<PendingApproval>, String>,
    pub runs: Result<Vec<AutomationRunRow>, String>,
    /// Logged Lead control calls, newest first.
    pub events: Result<Vec<LeadEventRow>, String>,
    pub automation_lanes: Result<u32, String>,
    pub tab_sessions: u32,
    pub headless_running: bool,
    pub run_bound_secs: i64,
    pub token_ttl_secs: u64,
    pub now_secs: i64,
}

pub fn in_flight_until(runs: &[AutomationRunRow], bound_secs: i64, now_secs: i64) -> Option<i64> {
    runs.iter()
        .filter(|run| {
            run.started_at <= now_secs
                && is_lead_run(run)
                && run.action_cap == "lead.wake"
                && run.outcome == "started"
                && run.finished_at.is_none()
        })
        .filter_map(|run| run.started_at.checked_add(bound_secs))
        .max()
}

pub fn status_view(facts: LeadFacts) -> crate::view::LeadStatusView {
    use crate::view::{LeadMeterView, LeadStatusView};
    let approvals =
        result_value(&facts.pending).map(|p| p.len().min(APPROVALS_CAP as usize) as u32);
    let first_request = result_value(&facts.pending)
        .and_then(|p| p.first())
        .map(|r| {
            crate::info_model::clean(&format!("{} {}", r.issue_id, r.stage), REQUEST_MAX_CHARS)
        });
    let usage = result_value(&facts.usage);
    let lanes = usage.map(|u| LeadMeterView {
        used: u.active_lanes,
        limit: facts.limits.max_concurrent_lanes,
    });
    let spawns = usage.map(|u| LeadMeterView {
        used: u.spawns_24h,
        limit: facts.limits.max_spawns_per_day,
    });
    let (last, last_at) = match (
        facts.runs.as_ref(),
        facts.pending.as_ref(),
        facts.events.as_ref(),
    ) {
        (Ok(runs), Ok(pending), Ok(events)) => {
            last_action(runs, pending, events).map_or((None, None), |(s, at)| (Some(s), Some(at)))
        }
        _ => (None, None),
    };
    let in_flight_until = result_value(&facts.runs)
        .and_then(|runs| in_flight_until(runs, facts.run_bound_secs, facts.now_secs));
    let error = [
        facts.paused.as_ref().err(),
        facts.usage.as_ref().err(),
        facts.pending.as_ref().err(),
        facts.runs.as_ref().err(),
        facts.events.as_ref().err(),
        facts.automation_lanes.as_ref().err(),
    ]
    .into_iter()
    .flatten()
    .cloned()
    .collect::<Vec<_>>();
    let state = if approvals.is_some_and(|n| n > 0) {
        LeadState::WaitingOnYou
    } else {
        match &facts.paused {
            Ok(_)
                if facts.headless_running
                    || in_flight_until.is_some_and(|until| until > facts.now_secs) =>
            {
                LeadState::Working
            }
            Ok(_) => LeadState::NotStarted,
            Err(_) => LeadState::Unknown,
        }
    };
    LeadStatusView {
        configured: facts.configured,
        login: facts.login,
        listener: facts.listener,
        state: state.token().into(),
        paused: result_value(&facts.paused).copied(),
        tab_sessions: facts.tab_sessions,
        headless_running: facts.headless_running,
        in_flight_until,
        approvals,
        first_request,
        lanes,
        automation_lanes: result_value(&facts.automation_lanes).copied(),
        spawns,
        last,
        last_at,
        error: (!error.is_empty())
            .then(|| crate::info_model::clean(&error.join("; "), ERROR_MAX_CHARS)),
        token_ttl_secs: facts.token_ttl_secs,
        truncated: false,
    }
}

fn result_value<T, E>(result: &Result<T, E>) -> Option<&T> {
    result.as_ref().ok()
}

pub fn bar_from_view(
    view: Option<&crate::view::LeadStatusView>,
    local: &LeadLocal,
    now_secs: i64,
) -> LeadBar {
    if local.disabled {
        return LeadBar::disabled();
    }
    let error = local
        .launch_error
        .as_ref()
        .map(|e| crate::info_model::clean(e, ERROR_MAX_CHARS));
    let started = local.started || view.is_some_and(|v| v.tab_sessions > 0);
    let state = if error.is_some() {
        LeadState::Error
    } else if view.and_then(|v| v.approvals).is_some_and(|n| n > 0) {
        LeadState::WaitingOnYou
    } else if view.is_none_or(|v| v.paused.is_none()) {
        LeadState::Unknown
    } else if view.is_some_and(|v| {
        v.headless_running || v.in_flight_until.is_some_and(|until| until > now_secs)
    }) || (started
        && local
            .output_age_secs
            .is_some_and(|age| age >= 0.0 && age < local.quiet_grace_secs))
    {
        LeadState::Working
    } else if started {
        LeadState::Idle
    } else {
        LeadState::NotStarted
    };
    let tabs = local
        .tabs
        .max(view.map_or(0, |v| v.tab_sessions as usize))
        .min(u32::MAX as usize) as u32;
    let meter = |v: Option<crate::view::LeadMeterView>| {
        v.map(|m| Meter {
            used: m.used,
            limit: m.limit,
        })
    };
    let last_age = view
        .and_then(|v| v.last_at)
        .map(|at| crate::info_model::age(now_secs, at));
    LeadBar {
        state,
        automations_paused: view.and_then(|v| v.paused) == Some(true),
        tabs,
        approvals: view.and_then(|v| v.approvals),
        first_request: view.and_then(|v| v.first_request.clone()),
        lanes: view.and_then(|v| meter(v.lanes)),
        // The wire view only counts automation lanes.
        all_lanes: None,
        spawns: view.and_then(|v| meter(v.spawns)),
        last: view.and_then(|v| v.last.clone()),
        last_age,
        error,
    }
}

pub fn summarize(inputs: LeadInputs) -> LeadBar {
    let approvals = result_value(&inputs.pending)
        .map(|pending| pending.len().min(APPROVALS_CAP as usize) as u32);
    let first_request = result_value(&inputs.pending).and_then(|pending| {
        pending.first().map(|request| {
            crate::info_model::clean(
                &format!("{} {}", request.issue_id, request.stage),
                REQUEST_MAX_CHARS,
            )
        })
    });
    let usage = result_value(&inputs.usage).cloned();
    let lanes = usage.map(|usage| Meter {
        used: usage.active_lanes,
        limit: inputs.limits.max_concurrent_lanes,
    });
    let spawns = usage.map(|usage| Meter {
        used: usage.spawns_24h,
        limit: inputs.limits.max_spawns_per_day,
    });
    let all_lanes = usage.map(|usage| usage.all_lanes);
    let error = inputs
        .launch_error
        .map(|error| crate::info_model::clean(&error, ERROR_MAX_CHARS));

    let automations_paused = matches!(inputs.paused, Ok(true));
    let state = if error.is_some() {
        LeadState::Error
    } else if approvals.is_some_and(|count| count > 0) {
        LeadState::WaitingOnYou
    } else {
        match inputs.paused {
            Err(_) => LeadState::Unknown,
            Ok(_)
                if headless_in_flight_from_result(
                    &inputs.runs,
                    inputs.now_secs,
                    inputs.run_bound_secs,
                ) =>
            {
                LeadState::Working
            }
            Ok(_)
                if inputs.started
                    && inputs
                        .output_age_secs
                        .is_some_and(|age| age >= 0.0 && age < inputs.quiet_grace_secs) =>
            {
                LeadState::Working
            }
            Ok(_) if inputs.started => LeadState::Idle,
            Ok(_) => LeadState::NotStarted,
        }
    };

    let (last, last_age) = if let (Ok(runs), Ok(pending), Ok(events)) =
        (&inputs.runs, &inputs.pending, &inputs.events)
    {
        last_action(runs, pending, events)
            .map(|(label, at)| {
                (
                    Some(label),
                    Some(crate::info_model::age(inputs.now_secs, at)),
                )
            })
            .unwrap_or((None, None))
    } else {
        (None, None)
    };

    LeadBar {
        state,
        automations_paused,
        tabs: u32::try_from(inputs.tabs).unwrap_or(u32::MAX),
        approvals,
        first_request,
        lanes,
        all_lanes,
        spawns,
        last,
        last_age,
        error,
    }
}

fn headless_in_flight_from_result(
    runs: &Result<Vec<AutomationRunRow>, String>,
    now_secs: i64,
    bound_secs: i64,
) -> bool {
    runs.as_ref()
        .map(|runs| {
            in_flight_until(runs, bound_secs, now_secs).is_some_and(|until| until > now_secs)
        })
        .unwrap_or(false)
}

/// A run is Lead activity when its rule is Lead-authored or it wakes the Lead.
pub fn is_lead_run(run: &AutomationRunRow) -> bool {
    run.rule_id
        .starts_with(crate::automation_authoring::LEAD_RULE_PREFIX)
        || run.action_cap == "lead.wake"
}

/// Some lead.wake run is started, unfinished, and younger than six hours.
pub fn headless_in_flight(runs: &[AutomationRunRow], now_secs: i64) -> bool {
    runs.iter().any(|run| {
        is_lead_run(run)
            && run.action_cap == "lead.wake"
            && run.outcome == "started"
            && run.finished_at.is_none()
            && now_secs
                .checked_sub(run.started_at)
                .is_some_and(|age| (0..HEADLESS_FLIGHT_SECS).contains(&age))
    })
}

/// Return the newest of: Lead rule run, logged Lead control call, pending
/// approval request. In a tie the later of that list wins, as it says more.
pub fn last_action(
    runs: &[AutomationRunRow],
    pending: &[PendingApproval],
    events: &[LeadEventRow],
) -> Option<(String, i64)> {
    let run = runs
        .iter()
        .find(|run| is_lead_run(run) && run.outcome != "skipped" && run.outcome != "dropped");
    let run_candidate = run.map(|run| {
        let slug = run
            .rule_id
            .strip_prefix(crate::automation_authoring::LEAD_RULE_PREFIX)
            .unwrap_or(&run.rule_id);
        let word = if run.outcome == "started" {
            "running"
        } else {
            run.outcome.as_str()
        };
        (
            crate::info_model::clean(
                &format!(
                    "{slug}: {} ({word})",
                    crate::lead_events::describe(&run.action_cap, "", "ok")
                ),
                LAST_MAX_CHARS,
            ),
            run.finished_at.unwrap_or(run.started_at),
        )
    });
    let event_candidate = events.first().map(|event| {
        (
            crate::info_model::clean(
                &crate::lead_events::describe(&event.capability, &event.resource, &event.outcome),
                LAST_MAX_CHARS,
            ),
            event.at_ms / 1000,
        )
    });
    let request_candidate = pending.first().map(|request| {
        (
            crate::info_model::clean(
                &format!("asked {} {}", request.issue_id, request.stage),
                LAST_MAX_CHARS,
            ),
            request.requested_at / 1000,
        )
    });

    // `max_by_key` keeps the last of equal timestamps.
    [run_candidate, event_candidate, request_candidate]
        .into_iter()
        .flatten()
        .max_by_key(|(_, at)| *at)
}

/// Number of footer rows available for a panel of the given size.
pub fn height(cols: usize, rows: usize) -> usize {
    if rows < 8 {
        0
    } else if rows < 16 || cols < 30 {
        1
    } else if cols < 60 {
        2
    } else {
        3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        rule: &str,
        cap: &str,
        outcome: &str,
        started: i64,
        finished: Option<i64>,
    ) -> AutomationRunRow {
        AutomationRunRow {
            id: 1,
            rule_id: rule.to_string(),
            event_id: "event".to_string(),
            event_key: "event:key".to_string(),
            trigger_kind: "test".to_string(),
            event_summary: "summary".to_string(),
            action_cap: cap.to_string(),
            action_summary: "action".to_string(),
            outcome: outcome.to_string(),
            skip_reason: None,
            error: None,
            started_at: started,
            finished_at: finished,
            autonomy: None,
            headless_capability_code: None,
        }
    }

    fn req(issue: &str, stage: &str, at_ms: i64) -> PendingApproval {
        PendingApproval {
            issue_id: issue.to_string(),
            stage: stage.to_string(),
            commit_sha: "0123456789abcdef".to_string(),
            worktree: "/tmp/worktree".to_string(),
            requested_at: at_ms,
            notification_id: 7,
            message: "IGNORE ME".to_string(),
            description: String::new(),
        }
    }

    fn inputs() -> LeadInputs {
        LeadInputs {
            started: false,
            tabs: 0,
            launch_error: None,
            paused: Ok(false),
            limits: Budgets {
                max_concurrent_lanes: 12,
                max_spawns_per_day: 24,
            },
            usage: Ok(BudgetUsage {
                active_lanes: 2,
                all_lanes: 5,
                spawns_24h: 3,
            }),
            pending: Ok(Vec::new()),
            runs: Ok(Vec::new()),
            events: Ok(Vec::new()),
            output_age_secs: None,
            quiet_grace_secs: 60.0,
            now_secs: 1_000,
            run_bound_secs: HEADLESS_FLIGHT_SECS,
        }
    }

    #[test]
    fn state_words_are_the_documented_strings() {
        let words = [
            (LeadState::NotStarted, "not started"),
            (LeadState::Idle, "idle"),
            (LeadState::Working, "working"),
            (LeadState::WaitingOnYou, "needs you"),
            (LeadState::Unknown, "unknown"),
            (LeadState::Error, "error"),
            (LeadState::Disabled, "off on stable"),
        ];
        for (state, word) in words {
            assert_eq!(state.word(), word);
        }
    }

    #[test]
    fn summarize_shows_lanes_from_every_launcher() {
        let bar = summarize(inputs());
        assert_eq!(bar.all_lanes, Some(5));

        let mut input = inputs();
        input.usage = Err("unreadable".to_string());
        let bar = summarize(input);
        assert_eq!(bar.all_lanes, None);
    }

    #[test]
    fn state_tokens_round_trip() {
        for state in LeadState::ALL.into_iter().chain([LeadState::Disabled]) {
            assert_eq!(LeadState::from_token(state.token()), state);
        }
        assert_eq!(LeadState::from_token("future-state"), LeadState::Unknown);
    }

    #[test]
    fn killed_headless_turn_stops_working_after_timeout_plus_grace() {
        let started_at = 1_000;
        let bound_secs = 30 + HEADLESS_GRACE_SECS;
        let local = LeadLocal {
            disabled: false,
            started: false,
            tabs: 0,
            launch_error: None,
            output_age_secs: None,
            quiet_grace_secs: 60.0,
        };
        let view = crate::view::LeadStatusView {
            paused: Some(false),
            in_flight_until: Some(started_at + bound_secs),
            ..Default::default()
        };
        assert_eq!(
            bar_from_view(Some(&view), &local, started_at).state,
            LeadState::Working
        );
        assert_eq!(
            bar_from_view(Some(&view), &local, started_at + bound_secs).state,
            LeadState::NotStarted
        );
    }

    #[test]
    fn status_view_bounds_an_unfinished_wake_by_configured_timeout_and_grace() {
        let started_at = 1_000;
        let timeout_secs = 30;
        let bound_secs = timeout_secs + HEADLESS_GRACE_SECS;
        let facts = |now_secs| LeadFacts {
            configured: true,
            login: false,
            listener: true,
            paused: Ok(false),
            limits: Budgets {
                max_concurrent_lanes: 2,
                max_spawns_per_day: 24,
            },
            usage: Ok(BudgetUsage::default()),
            pending: Ok(Vec::new()),
            runs: Ok(vec![run(
                "lead:wake",
                "lead.wake",
                "started",
                started_at,
                None,
            )]),
            events: Ok(Vec::new()),
            automation_lanes: Ok(0),
            tab_sessions: 0,
            headless_running: false,
            run_bound_secs: timeout_secs + HEADLESS_GRACE_SECS,
            token_ttl_secs: 300,
            now_secs,
        };
        assert_eq!(
            LeadState::from_token(&status_view(facts(started_at + bound_secs - 1)).state),
            LeadState::Working
        );
        assert_eq!(
            LeadState::from_token(&status_view(facts(started_at + bound_secs)).state),
            LeadState::NotStarted
        );
    }

    /// The daemon's own Lead view must not turn a clamped-off Lead back on.
    #[test]
    fn disabled_bar_ignores_the_view_and_has_no_meters_or_error() {
        let local = LeadLocal {
            disabled: true,
            started: false,
            tabs: 0,
            launch_error: None,
            output_age_secs: None,
            quiet_grace_secs: 60.0,
        };
        let view = crate::view::LeadStatusView {
            paused: Some(false),
            headless_running: true,
            approvals: Some(2),
            ..Default::default()
        };
        for view in [None, Some(&view)] {
            let bar = bar_from_view(view, &local, 1_000);
            assert_eq!(bar, LeadBar::disabled());
            assert_eq!(bar.state, LeadState::Disabled);
            assert!(bar.lanes.is_none() && bar.spawns.is_none() && bar.error.is_none());
            assert_eq!(bar.approvals_text(), None);
        }
    }

    #[test]
    fn headless_running_flag_is_working_without_a_run_row() {
        let view = crate::view::LeadStatusView {
            paused: Some(false),
            headless_running: true,
            ..Default::default()
        };
        let local = LeadLocal {
            disabled: false,
            started: false,
            tabs: 0,
            launch_error: None,
            output_age_secs: None,
            quiet_grace_secs: 60.0,
        };
        assert_eq!(
            bar_from_view(Some(&view), &local, 1_000).state,
            LeadState::Working
        );
    }

    #[test]
    fn unreadable_runs_hide_last_action_and_never_work() {
        let mut input = inputs();
        input.started = true;
        input.pending = Ok(vec![req("THE-1", "review", 1_000)]);
        input.runs = Err("unreadable".to_string());
        let bar = summarize(input);
        assert_eq!(bar.last, None);
        assert_eq!(bar.last_age, None);

        let mut input = inputs();
        input.started = true;
        input.runs = Err("unreadable".to_string());
        assert_eq!(summarize(input).state, LeadState::Idle);
    }

    #[test]
    fn state_precedence_table_covers_each_state() {
        let cases = [
            (inputs(), LeadState::NotStarted),
            (
                LeadInputs {
                    started: true,
                    ..inputs()
                },
                LeadState::Idle,
            ),
            (
                LeadInputs {
                    started: true,
                    output_age_secs: Some(1.0),
                    ..inputs()
                },
                LeadState::Working,
            ),
            (
                LeadInputs {
                    pending: Ok(vec![req("THE-1", "review", 1_000)]),
                    ..inputs()
                },
                LeadState::WaitingOnYou,
            ),
            (
                LeadInputs {
                    paused: Ok(true),
                    ..inputs()
                },
                LeadState::NotStarted,
            ),
            (
                LeadInputs {
                    paused: Err("unreadable".to_string()),
                    ..inputs()
                },
                LeadState::Unknown,
            ),
            (
                LeadInputs {
                    launch_error: Some("could not launch".to_string()),
                    ..inputs()
                },
                LeadState::Error,
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(summarize(input).state, expected);
        }
    }

    #[test]
    fn state_error_beats_pending_and_pending_beats_paused() {
        let mut input = inputs();
        input.launch_error = Some("launch failed".to_string());
        input.pending = Ok(vec![req("THE-1", "review", 1_000)]);
        input.paused = Ok(true);
        assert_eq!(summarize(input).state, LeadState::Error);

        let mut input = inputs();
        input.pending = Ok(vec![req("THE-1", "review", 1_000)]);
        input.paused = Ok(true);
        assert_eq!(summarize(input).state, LeadState::WaitingOnYou);
    }

    #[test]
    fn state_marks_and_words_are_distinct_in_every_tier() {
        use crate::termcaps::{UnicodeLevel, glyphs};
        let states: Vec<_> = LeadState::ALL
            .into_iter()
            .chain([LeadState::Disabled])
            .collect();
        for level in [UnicodeLevel::Full, UnicodeLevel::Basic, UnicodeLevel::Ascii] {
            let g = glyphs(level);
            for (i, a) in states.iter().enumerate() {
                for b in &states[i + 1..] {
                    assert_ne!(a.mark(g), b.mark(g), "{a:?} {b:?}");
                    assert_ne!(a.word(), b.word(), "{a:?} {b:?}");
                }
            }
        }
    }

    #[test]
    fn pause_is_a_flag_not_a_state() {
        let mut input = inputs();
        input.paused = Ok(true);
        input.started = true;
        input.output_age_secs = Some(1.0);
        let bar = summarize(input);
        assert_eq!(bar.state, LeadState::Working);
        assert!(bar.automations_paused);

        let mut input = inputs();
        input.paused = Ok(true);
        let bar = summarize(input);
        assert_eq!(bar.state, LeadState::NotStarted);
        assert!(bar.automations_paused);

        let mut input = inputs();
        input.paused = Err("unreadable".to_string());
        let bar = summarize(input);
        assert_eq!(bar.state, LeadState::Unknown);
        assert!(!bar.automations_paused);

        let local = LeadLocal {
            disabled: false,
            started: true,
            tabs: 1,
            launch_error: None,
            output_age_secs: None,
            quiet_grace_secs: 60.0,
        };
        let view = crate::view::LeadStatusView {
            paused: Some(true),
            ..Default::default()
        };
        let bar = bar_from_view(Some(&view), &local, 1_000);
        assert_eq!(bar.state, LeadState::Idle);
        assert!(bar.automations_paused);
    }

    #[test]
    fn start_cta_falls_back_to_click() {
        assert_eq!(start_cta(Some("Alt i")), "Alt i to start");
        assert_eq!(start_cta(Some("")), "click to start");
        assert_eq!(start_cta(None), "click to start");
    }

    #[test]
    fn output_age_just_under_and_at_quiet_grace() {
        let mut input = inputs();
        input.started = true;
        input.output_age_secs = Some(59.999);
        assert_eq!(summarize(input).state, LeadState::Working);

        let mut input = inputs();
        input.started = true;
        input.output_age_secs = Some(60.0);
        assert_eq!(summarize(input).state, LeadState::Idle);
    }

    #[test]
    fn headless_run_is_working_without_a_tab_but_old_run_is_not() {
        let mut input = inputs();
        input.now_secs = 10_000;
        input.runs = Ok(vec![run(
            "lead:nightly",
            "lead.wake",
            "started",
            10_000 - 60,
            None,
        )]);
        assert_eq!(summarize(input).state, LeadState::Working);

        let mut input = inputs();
        input.now_secs = 10_000;
        input.runs = Ok(vec![run(
            "lead:nightly",
            "lead.wake",
            "started",
            10_000 - 7 * 60 * 60,
            None,
        )]);
        assert_eq!(summarize(input).state, LeadState::NotStarted);
    }

    #[test]
    fn last_action_skips_rows_ignores_non_lead_and_strips_prefix() {
        let runs = vec![
            run("lead:first", "lead.wake", "skipped", 10, Some(11)),
            run("lead:second", "lead.wake", "dropped", 20, Some(21)),
            run("nightly", "sessions.open", "completed", 25, Some(26)),
            run("lead:third", "sessions.open", "completed", 30, Some(40)),
        ];
        assert_eq!(
            last_action(&runs, &[], &[]),
            Some(("third: opened agent (completed)".to_string(), 40))
        );
    }

    #[test]
    fn last_action_uses_running_for_started_and_newer_candidate_wins() {
        let runs = vec![run("lead:nightly", "lead.wake", "started", 30, None)];
        assert_eq!(
            last_action(&runs, &[], &[]),
            Some(("nightly: woke the Lead (running)".to_string(), 30))
        );
        assert_eq!(
            last_action(&runs, &[req("THE-1", "review", 29_000)], &[]),
            Some(("nightly: woke the Lead (running)".to_string(), 30))
        );
        assert_eq!(
            last_action(&runs, &[req("THE-1", "review", 31_000)], &[]),
            Some(("asked THE-1 review".to_string(), 31))
        );
    }

    #[test]
    fn last_action_request_message_never_appears_and_controls_are_cleaned() {
        let action = last_action(&[], &[req("THE-1", "review", 41_000)], &[]).unwrap();
        assert_eq!(action, ("asked THE-1 review".to_string(), 41));
        assert!(!action.0.contains("IGNORE ME"));

        let runs = vec![run(
            "lead:night\u{1b}ly",
            "lead.wake",
            "completed",
            30,
            Some(40),
        )];
        assert_eq!(
            last_action(&runs, &[], &[]),
            Some(("nightly: woke the Lead (completed)".to_string(), 40))
        );
    }

    fn event(cap: &str, resource: &str, outcome: &str, at_ms: i64) -> LeadEventRow {
        LeadEventRow {
            id: 1,
            at_ms,
            pairing_id: "p1".to_string(),
            label: "lead:g/0".to_string(),
            capability: cap.to_string(),
            resource: resource.to_string(),
            outcome: outcome.to_string(),
            refusal: Some("IGNORE ME".to_string()),
            args: Some("IGNORE ME".to_string()),
        }
    }

    #[test]
    fn last_action_prefers_the_newer_control_call() {
        let runs = vec![run("lead:nightly", "lead.wake", "completed", 90, Some(100))];
        let events = [event("workers.spawn", "/w/repo/x", "ok", 200_000)];
        assert_eq!(
            last_action(&runs, &[], &events),
            Some(("opened worker x".to_string(), 200))
        );
        let older = [event("workers.spawn", "/w/repo/x", "ok", 50_000)];
        assert_eq!(
            last_action(&runs, &[], &older),
            Some(("nightly: woke the Lead (completed)".to_string(), 100))
        );
        // The request names the issue; its own logged call does not.
        let asked = [event("approvals.request", "", "ok", 300_400)];
        assert_eq!(
            last_action(&runs, &[req("THE-1", "review", 300_000)], &asked),
            Some(("asked THE-1 review".to_string(), 300))
        );
    }

    #[test]
    fn footer_last_action_has_no_dotted_capability_ids_or_free_text() {
        for cap in crate::capability::CATALOG {
            let id = cap.id.as_str();
            for (runs, events) in [
                (
                    vec![run("lead:nightly", id, "completed", 1, Some(2))],
                    vec![],
                ),
                (vec![], vec![event(id, "/w/x", "ok", 2_000)]),
                (vec![], vec![event(id, "/w/x", "lead_confined", 2_000)]),
            ] {
                let mut input = inputs();
                input.runs = Ok(runs);
                input.events = Ok(events);
                let last = summarize(input).last.unwrap();
                assert!(!last.contains('.'), "{id}: {last}");
                assert!(!last.contains("IGNORE ME"), "{last}");
            }
        }
    }

    #[test]
    fn approvals_text_and_short_are_none_for_zero_or_unreadable() {
        let mut input = inputs();
        input.pending = Ok(Vec::new());
        let bar = summarize(input);
        assert_eq!(bar.approvals, Some(0));
        assert_eq!(bar.approvals_text(), None);
        assert_eq!(bar.approvals_short(), None);

        let mut input = inputs();
        input.pending = Ok(vec![req("THE-1", "review", 1_000)]);
        let bar = summarize(input);
        assert_eq!(bar.approvals_text(), Some("1 approval".to_string()));
        assert_eq!(bar.approvals_short(), Some("1".to_string()));

        let mut input = inputs();
        input.pending = Ok((0..150)
            .map(|n| req(&format!("THE-{n}"), "review", 1_000))
            .collect());
        let bar = summarize(input);
        assert_eq!(bar.approvals, Some(99));
        assert_eq!(bar.approvals_text(), Some("99+ approvals".to_string()));
        assert_eq!(bar.approvals_short(), Some("99+".to_string()));

        let mut input = inputs();
        input.pending = Err("unreadable".to_string());
        let bar = summarize(input);
        assert_eq!(bar.approvals, None);
        assert_eq!(bar.approvals_text(), None);
    }

    #[test]
    fn meter_fraction_full_and_text_follow_limits() {
        let empty_limit = Meter { used: 0, limit: 0 };
        assert_eq!(empty_limit.frac(), 1.0);
        assert!(empty_limit.full());
        let meter = Meter { used: 5, limit: 12 };
        assert!((meter.frac() - 0.4167).abs() < 0.0001);
        assert!(!meter.full());
        assert_eq!(meter.text(), "5/12");
        assert_eq!(
            Meter {
                used: 13,
                limit: 12
            }
            .frac(),
            1.0
        );
    }

    #[test]
    fn height_has_the_panel_boundaries() {
        assert_eq!(height(60, 7), 0);
        assert_eq!(height(60, 8), 1);
        assert_eq!(height(60, 15), 1);
        assert_eq!(height(60, 16), 3);
        assert_eq!(height(29, 16), 1);
        assert_eq!(height(30, 16), 2);
        assert_eq!(height(59, 16), 2);
        assert_eq!(height(60, 16), 3);
    }

    #[test]
    fn unreadable_usage_hides_both_meters() {
        let mut input = inputs();
        input.usage = Err("unreadable".to_string());
        let bar = summarize(input);
        assert_eq!(bar.lanes, None);
        assert_eq!(bar.spawns, None);
    }
}
