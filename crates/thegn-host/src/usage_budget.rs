//! Host-edge formatting and routing facts for model-proxy budget-cap alerts.

use thegn_core::budget_alert::BudgetBreachFact;
use thegn_core::notification::NotificationKind;
use thegn_core::terminal_text::is_terminal_sensitive;

/// A bounded notification projection: exactly one stable fact per breached
/// scope/window/dimension, with no changing spend value in its identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BudgetNotification {
    pub kind: &'static str,
    pub source_ref: String,
    pub message: String,
    pub worktree: String,
}

/// Notification strings eventually reach termwiz `Change::Text`, where CR/LF
/// are cursor movement rather than inert glyphs. Scope names are configured
/// text (and worktree paths are valid Unix strings), so make controls visible
/// instead of letting them escape the notification's clip rectangle.
fn safe_scope_text(scope: &str) -> String {
    let mut safe = String::with_capacity(scope.len());
    for c in scope.chars() {
        if c == '\\' {
            safe.push_str("\\\\");
        } else if is_terminal_sensitive(c) {
            safe.extend(c.escape_default());
        } else {
            safe.push(c);
        }
    }
    safe
}

pub(crate) fn notification(fact: &BudgetBreachFact) -> BudgetNotification {
    let dimension = fact.dimension.as_str();
    let safe_scope = safe_scope_text(&fact.scope);
    let scope = if safe_scope.is_empty() {
        "unknown scope".to_string()
    } else {
        safe_scope
    };
    BudgetNotification {
        kind: NotificationKind::UsageLimit.as_str(),
        source_ref: format!(
            "model-proxy-budget:{scope}:{}:{dimension}",
            fact.window_start_ms
        ),
        message: format!("Model-proxy {dimension} budget reached for {scope}"),
        worktree: fact
            .scope
            .strip_prefix("worktree:")
            .filter(|path| !path.is_empty() && !path.chars().any(is_terminal_sensitive))
            .unwrap_or("")
            .to_string(),
    }
}

/// Cloud-worker budget alerts (THE-2879): one per worker paused at its cap
/// (keyed by worker and cap, so a raise that is reached again alerts again)
/// and one per UTC day the metered daily cap is reached.
pub(crate) fn worker_notifications(
    paused: &[thegn_core::db_workers::CloudWorkerRow],
    spend: &thegn_core::worker_budget::WorkerSpend,
    workers: &thegn_core::config_workers::WorkersConfig,
    now_ms: i64,
) -> Vec<BudgetNotification> {
    use thegn_core::worker_budget::spend_label;
    let mut alerts: Vec<BudgetNotification> = paused
        .iter()
        .map(|row| {
            let budget = row.budget_usd.unwrap_or(0.0);
            BudgetNotification {
                kind: NotificationKind::UsageLimit.as_str(),
                source_ref: format!("worker-budget:{}:{budget}", row.id),
                message: format!(
                    "Worker {} paused at its ${budget:.2} budget ({} spent); raise with `thegn worker budget {} --raise <usd>`",
                    safe_scope_text(&row.id),
                    spend_label(row.cost_usd, false),
                    safe_scope_text(&row.id),
                ),
                worktree: Some(row.worktree.as_str())
                    .filter(|path| !path.is_empty() && !path.chars().any(char::is_control))
                    .unwrap_or("")
                    .to_string(),
            }
        })
        .collect();
    if workers.allow_metered
        && workers.metered_daily_usd > 0.0
        && spend.metered_today_usd >= workers.metered_daily_usd
    {
        alerts.push(BudgetNotification {
            kind: NotificationKind::UsageLimit.as_str(),
            source_ref: format!(
                "worker-metered-daily:{}",
                thegn_core::worker_budget::utc_day(now_ms)
            ),
            message: format!(
                "Metered worker daily cap reached: {} of ${:.2} today; new metered workers are refused",
                spend_label(spend.metered_today_usd, spend.stale),
                workers.metered_daily_usd
            ),
            worktree: String::new(),
        });
    }
    alerts
}

/// Emit the worker budget alerts through the common notification route.
/// Blocking: call from a worker thread (the fleet poll), never the loop.
pub(crate) fn notify_worker_budgets(workers: &thegn_core::config_workers::WorkersConfig) {
    let db = match thegn_core::db::Db::open() {
        Ok(db) => db,
        Err(error) => {
            tracing::debug!(target: "thegn::worker", %error, "worker budget alerts: database open failed");
            return;
        }
    };
    notify_worker_budgets_in(&db, workers, thegn_core::util::now_ms());
}

pub(crate) fn notify_worker_budgets_in(
    db: &thegn_core::db::Db,
    workers: &thegn_core::config_workers::WorkersConfig,
    now_ms: i64,
) {
    let read = db
        .cloud_workers(None)
        .map(|rows| {
            rows.into_iter()
                .filter(|row| {
                    row.state == thegn_core::worker::WorkerState::PausedBudget
                        || row.note.as_deref().is_some_and(|note| {
                            note.starts_with("budget reached; provider cannot pause")
                        })
                })
                .collect::<Vec<_>>()
        })
        .and_then(|paused| {
            db.cloud_worker_spend_today(now_ms)
                .map(|spend| (paused, spend))
        });
    let (paused, spend) = match read {
        Ok(read) => read,
        Err(error) => {
            tracing::debug!(target: "thegn::worker", %error, "worker budget alerts: ledger read failed");
            return;
        }
    };
    for alert in worker_notifications(&paused, &spend, workers, now_ms) {
        if let Err(error) = crate::automation_events::emit_once(
            db,
            alert.kind,
            &alert.source_ref,
            &alert.message,
            &alert.worktree,
        ) {
            tracing::debug!(target: "thegn::worker", %error, "worker budget notification write failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::budget_alert::BudgetDimension;

    #[test]
    fn worker_alerts_cover_paused_workers_and_the_daily_cap_once() {
        use thegn_core::db_workers::NewCloudWorker;
        use thegn_core::worker::{BillingClass, WorkerState};
        use thegn_core::worker_budget::WorkerLimits;
        let db = thegn_core::db::Db::open_memory().unwrap();
        let new = |id| NewCloudWorker {
            id,
            env: "build-host-1",
            provider: "fake-worker",
            provider_account: "default",
            worktree: "/repo/wt",
            base_sha: "abc",
            issue_id: "worker:alert",
            billing: BillingClass::Metered,
            budget_usd: Some(1.0),
            max_turns: None,
            timeout_ms: None,
        };
        db.cloud_worker_begin(new("w1"), &WorkerLimits::unlimited())
            .unwrap();
        db.cloud_worker_apply_state("w1", WorkerState::Starting, false, None, None)
            .unwrap();
        db.cloud_worker_apply_state("w1", WorkerState::Running, false, Some(2.0), None)
            .unwrap();
        db.cloud_worker_apply_state("w1", WorkerState::PausedBudget, false, None, None)
            .unwrap();
        let workers = thegn_core::config_workers::WorkersConfig {
            allow_metered: true,
            metered_daily_usd: 2.0,
            ..Default::default()
        };
        let now = thegn_core::util::now_ms();
        let paused = db.cloud_workers_paused_budget().unwrap();
        let spend = db.cloud_worker_spend_today(now).unwrap();
        let alerts = worker_notifications(&paused, &spend, &workers, now);
        assert_eq!(alerts.len(), 2, "{alerts:?}");
        assert_eq!(alerts[0].source_ref, "worker-budget:w1:1");
        assert!(alerts[0].message.contains("w1 paused at its $1.00 budget"));
        assert_eq!(alerts[0].worktree, "/repo/wt");
        assert!(
            alerts[1].message.contains("daily cap reached"),
            "{}",
            alerts[1].message
        );
        let count = |db: &thegn_core::db::Db| {
            use thegn_core::store::NotificationStore as _;
            db.get_all_notifications(100)
                .unwrap()
                .iter()
                .filter(|n| n.source_ref.starts_with("worker-"))
                .count()
        };
        notify_worker_budgets_in(&db, &workers, now);
        notify_worker_budgets_in(&db, &workers, now);
        assert_eq!(count(&db), 2, "each fact alerts once");
        // Below the cap and nothing paused: no alert.
        let quiet = worker_notifications(
            &[],
            &thegn_core::worker_budget::WorkerSpend::default(),
            &workers,
            now,
        );
        assert!(quiet.is_empty());
    }

    fn fact(scope: &str, dimension: BudgetDimension) -> BudgetBreachFact {
        BudgetBreachFact {
            scope: scope.into(),
            window_start_ms: 1234,
            spent_tokens: 99,
            spent_cost: 1.25,
            dimension,
        }
    }

    #[test]
    fn source_key_is_stable_and_dimension_specific() {
        let token = notification(&fact("agent:alice", BudgetDimension::Tokens));
        let cost = notification(&fact("agent:alice", BudgetDimension::Cost));
        assert_eq!(token.kind, "usage_limit");
        assert_eq!(
            token.source_ref,
            "model-proxy-budget:agent:alice:1234:tokens"
        );
        assert_eq!(cost.source_ref, "model-proxy-budget:agent:alice:1234:cost");
        assert_eq!(
            notification(&fact("agent:alice", BudgetDimension::Tokens)),
            token
        );
    }

    #[test]
    fn message_distinguishes_token_and_cost_caps() {
        assert_eq!(
            notification(&fact("global", BudgetDimension::Tokens)).message,
            "Model-proxy tokens budget reached for global"
        );
        assert_eq!(
            notification(&fact("global", BudgetDimension::Cost)).message,
            "Model-proxy cost budget reached for global"
        );
    }

    #[test]
    fn only_nonempty_worktree_scopes_route_to_a_worktree() {
        assert_eq!(
            notification(&fact("worktree:/repo/wt", BudgetDimension::Tokens)).worktree,
            "/repo/wt"
        );
        assert!(
            notification(&fact("worktree:", BudgetDimension::Tokens))
                .worktree
                .is_empty()
        );
        assert!(
            notification(&fact("workspace:/repo", BudgetDimension::Tokens))
                .worktree
                .is_empty()
        );
    }

    #[test]
    fn empty_and_unknown_scopes_degrade_safely() {
        let empty = notification(&fact("", BudgetDimension::Cost));
        assert_eq!(
            empty.message,
            "Model-proxy cost budget reached for unknown scope"
        );
        assert!(empty.worktree.is_empty());

        let unknown = notification(&fact("custom", BudgetDimension::Tokens));
        assert_eq!(
            unknown.message,
            "Model-proxy tokens budget reached for custom"
        );
        assert!(unknown.worktree.is_empty());
    }

    #[test]
    fn control_characters_cannot_escape_notification_rendering() {
        let alert = notification(&fact(
            "worktree:/repo/evil\r\nname",
            BudgetDimension::Tokens,
        ));
        assert_eq!(
            alert.source_ref,
            "model-proxy-budget:worktree:/repo/evil\\r\\nname:1234:tokens"
        );
        assert_eq!(
            alert.message,
            "Model-proxy tokens budget reached for worktree:/repo/evil\\r\\nname"
        );
        assert!(!alert.source_ref.chars().any(char::is_control));
        assert!(!alert.message.chars().any(char::is_control));
        assert!(alert.worktree.is_empty());
    }

    #[test]
    fn unicode_format_characters_are_escaped_and_cannot_route_to_a_worktree() {
        let alert = notification(&fact(
            "worktree:/repo/\u{202e}evil",
            BudgetDimension::Tokens,
        ));

        assert_eq!(
            alert.source_ref,
            "model-proxy-budget:worktree:/repo/\\u{202e}evil:1234:tokens"
        );
        assert_eq!(
            alert.message,
            "Model-proxy tokens budget reached for worktree:/repo/\\u{202e}evil"
        );
        assert!(!alert.source_ref.chars().any(is_terminal_sensitive));
        assert!(!alert.message.chars().any(is_terminal_sensitive));
        assert!(alert.worktree.is_empty());
    }

    #[test]
    fn escaped_scope_identities_distinguish_format_characters_from_escape_text() {
        let actual = notification(&fact(
            "worktree:/repo/\u{202e}evil",
            BudgetDimension::Tokens,
        ));
        let literal = notification(&fact(
            r"worktree:/repo/\u{202e}evil",
            BudgetDimension::Tokens,
        ));

        assert_ne!(actual.source_ref, literal.source_ref);
        assert_ne!(actual.message, literal.message);
        assert!(actual.worktree.is_empty());
        assert_eq!(literal.worktree, r"/repo/\u{202e}evil");
        assert_eq!(
            actual.source_ref,
            "model-proxy-budget:worktree:/repo/\\u{202e}evil:1234:tokens"
        );
        assert_eq!(
            literal.source_ref,
            "model-proxy-budget:worktree:/repo/\\\\u{202e}evil:1234:tokens"
        );
    }
}
