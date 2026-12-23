//! Merge-queue drain notifications shared by the TUI and CLI.
//!
//! CLI drains have no desktop/event bus, so they record routed notices in the
//! inbox only. Hold dedupe checks unread inbox rows and therefore survives a
//! process restart; marking or clearing a notice allows the next hold to show.

use thegn_core::attention::MqStatus;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::notification::NotificationKind;
use thegn_core::notification_route::{self, RouteCtx};
use thegn_core::store::NotificationStore;

use crate::merge_driver::{DriveOutcome, DriveStep};

pub(crate) fn step_notification(
    status: MqStatus,
    branch: &str,
    detail: &str,
) -> Option<(NotificationKind, String)> {
    match status {
        MqStatus::Landed => Some((
            NotificationKind::QueueLanded,
            if detail.contains(crate::integrate::UNTRUSTED_GATE_LABEL) {
                format!(
                    "merge queue: {branch} landed — {}",
                    crate::integrate::UNTRUSTED_GATE_LABEL
                )
            } else {
                format!("merge queue: {branch} landed")
            },
        )),
        MqStatus::Ready => Some((
            NotificationKind::QueueReady,
            if detail.contains(crate::integrate::UNTRUSTED_GATE_LABEL) {
                format!(
                    "merge queue: {branch} ready to land — {}",
                    crate::integrate::UNTRUSTED_GATE_LABEL
                )
            } else {
                format!("merge queue: {branch} ready to land")
            },
        )),
        MqStatus::NeedsHuman => Some((
            NotificationKind::QueueNeedsHuman,
            format!(
                "merge queue: {branch} needs a human — {}",
                bounded_needs_human_headline(detail)
            ),
        )),
        MqStatus::GateError | MqStatus::AgentBlocked => {
            if let Some(headline) = thegn_core::merge_identity_drift::hold_headline(detail) {
                let headline = if let Some(reason_headline) =
                    headline.strip_suffix(thegn_core::merge_identity_drift::REENQUEUE_SUFFIX)
                {
                    format!(
                        "{}{}",
                        bounded_headline(reason_headline),
                        thegn_core::merge_identity_drift::REENQUEUE_SUFFIX
                    )
                } else {
                    bounded_headline(&headline)
                };
                return Some((
                    NotificationKind::QueueNeedsHuman,
                    format!(
                        "merge queue: {branch} held (identity changed since enqueue): {}",
                        headline
                    ),
                ));
            }
            let headline = bounded_headline(detail);
            Some((
                NotificationKind::QueueNeedsHuman,
                format!(
                    "merge queue: {branch} held (environment/policy, not a code verdict): {headline}"
                ),
            ))
        }
        MqStatus::Deferred => Some((
            NotificationKind::QueueHeld,
            format!(
                "merge queue: {branch} deferred (not landed): {}",
                bounded_headline(detail)
            ),
        )),
        MqStatus::GateFailed => Some((
            NotificationKind::QueueHeld,
            format!(
                "merge queue: {branch} gate failed (red build): {}",
                bounded_headline(detail)
            ),
        )),
        MqStatus::Queued | MqStatus::Folding | MqStatus::Verifying | MqStatus::AgentRunning => None,
    }
}

pub(crate) fn hold_signature(status: MqStatus, branch: &str) -> Option<String> {
    match status {
        MqStatus::Deferred => Some(format!("merge queue: {branch} deferred")),
        MqStatus::GateFailed => Some(format!("merge queue: {branch} gate failed")),
        _ => None,
    }
}

pub(crate) fn bounded_headline(detail: &str) -> String {
    let headline = detail.lines().next().unwrap_or_default();
    thegn_core::notification_render::truncate_chars(headline, 200, "…")
}

fn bounded_needs_human_headline(detail: &str) -> String {
    let headline = detail.lines().next().unwrap_or_default();
    let gate_suffix = format!(" — {}", crate::integrate::UNTRUSTED_GATE_LABEL);
    if let Some(diagnostic) = headline.strip_suffix(&gate_suffix) {
        let diagnostic_limit = 200usize.saturating_sub(gate_suffix.chars().count());
        format!(
            "{}{}",
            thegn_core::notification_render::truncate_chars(diagnostic, diagnostic_limit, "…"),
            gate_suffix
        )
    } else {
        thegn_core::notification_render::truncate_chars(headline, 200, "…")
    }
}

pub(crate) fn done_notifications(out: &DriveOutcome) -> Vec<(NotificationKind, String, String)> {
    let mut notifications = Vec::new();
    for failure in &out.bookkeeping_failed {
        let error = bounded_headline(&failure.error);
        notifications.push((
            NotificationKind::QueueNeedsHuman,
            format!("bookkeeping:{}:{}", failure.target, failure.new_oid),
            format!(
                "merge queue: {} landed on {} ({}→{}) but bookkeeping failed: {}; run `thegn merge drain` to reconcile",
                failure.branch, failure.target, failure.old_oid, failure.new_oid, error
            ),
        ));
    }
    for line in &out.persistence_errors {
        notifications.push((
            NotificationKind::QueueNeedsHuman,
            format!("persistence:{line}"),
            format!("merge queue state write failed: {}", bounded_headline(line)),
        ));
    }
    notifications
}

#[derive(Debug)]
pub(crate) struct CliDrainStep {
    worktree: String,
    branch: String,
    status: MqStatus,
    detail: String,
}

pub(crate) fn collect_step(
    steps: &mut Vec<CliDrainStep>,
    step: &DriveStep<'_>,
    json: bool,
) -> bool {
    if let Some(status) = MqStatus::parse(step.status) {
        steps.push(CliDrainStep {
            worktree: step.worktree.to_string(),
            branch: step.branch.to_string(),
            status,
            detail: step.detail.to_string(),
        });
    }
    !json
}

pub(crate) fn record_cli_drain(cfg: &Config, db: &Db, steps: &[CliDrainStep], out: &DriveOutcome) {
    drop(record_headless_drain(cfg, db, steps, out));
}

/// Record a headless drain's routed notices in the inbox and return the ids of
/// the rows it wrote, so a caller with an event feed (the daemon's service
/// worker) can announce them. Same routing and hold dedupe as a CLI drain.
pub(crate) fn record_headless_drain(
    cfg: &Config,
    db: &Db,
    steps: &[CliDrainStep],
    out: &DriveOutcome,
) -> Vec<i64> {
    let mut recorded = Vec::new();
    let effective = cfg.effective_notifications(None);
    let ctx = RouteCtx {
        now_local: Some(chrono::Local::now().naive_local()),
        active_mode: effective.active_mode.clone(),
        active_profile: cfg.profile.clone(),
        ..RouteCtx::default()
    };

    for step in steps {
        let Some((kind, message)) = step_notification(step.status, &step.branch, &step.detail)
        else {
            continue;
        };
        // The typed fact is part of the settled landing contract, independent
        // of whether routing permits a human-facing inbox notification.
        if step.status == MqStatus::Landed {
            let origin = crate::automation_events::take_merge_origin(db, &step.worktree);
            crate::automation_events::submit_fact(
                thegn_core::automation::AutomationEventKind::MergeLanded,
                format!("merge:{}", step.worktree),
                Some(step.worktree.clone()),
                Some(message.clone()),
                crate::automation_events::EventFacts {
                    origin,
                    ..Default::default()
                },
            );
        }
        let signature = hold_signature(step.status, &step.branch);
        let decision = notification_route::decide(
            kind,
            &step.worktree,
            &message,
            &step.worktree,
            &effective,
            &ctx,
        );
        if !decision.record {
            continue;
        }
        if let Some(signature) = signature.as_deref() {
            match hold_already_unread(db, kind, &step.worktree, signature) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    target: "thegn::merge",
                    %error,
                    worktree = %step.worktree,
                    "could not check merge queue hold dedupe; recording notice"
                ),
            }
        }
        match db.put_notification(kind.as_str(), &step.worktree, &message, &step.worktree) {
            Ok(id) => recorded.push(id),
            Err(error) => {
                tracing::warn!(target: "thegn::merge", %error, "could not record CLI merge queue notification");
            }
        }
    }

    for (kind, source_ref, message) in done_notifications(out) {
        let decision = notification_route::decide(kind, "", &message, "", &effective, &ctx);
        if !decision.record {
            continue;
        }
        let result = if source_ref.starts_with("persistence:") {
            db.put_notification_if_unread_absent(kind.as_str(), "", &message, "")
        } else {
            db.put_notification_once_id(kind.as_str(), "", &message, "")
        };
        match result {
            Ok(Some(id)) => recorded.push(id),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(target: "thegn::merge", %error, "could not record CLI merge queue completion notification");
            }
        }
    }
    recorded
}

pub(crate) fn hold_already_unread(
    db: &Db,
    kind: NotificationKind,
    worktree: &str,
    signature: &str,
) -> anyhow::Result<bool> {
    Ok(db.get_unread_notifications()?.iter().any(|notification| {
        notification.kind == kind
            && notification.worktree_path == worktree
            && notification.message.starts_with(signature)
    }))
}

#[cfg(test)]
mod tests {
    use super::{
        CliDrainStep, collect_step, done_notifications, hold_signature, record_cli_drain,
        step_notification,
    };
    use crate::merge_driver::{DriveOutcome, DriveStep, RefAdvancedBookkeepingFailed};
    use thegn_core::attention::MqStatus;
    use thegn_core::config::Config;
    use thegn_core::db::Db;
    use thegn_core::notification::NotificationKind;
    use thegn_core::store::NotificationStore;

    fn step(worktree: &str, branch: &str, status: MqStatus, detail: &str) -> CliDrainStep {
        CliDrainStep {
            worktree: worktree.to_string(),
            branch: branch.to_string(),
            status,
            detail: detail.to_string(),
        }
    }

    #[test]
    fn cli_drain_records_hold_and_landed_notifications() {
        let db = Db::open_memory().unwrap();
        let steps = vec![
            step("/work/feat-a", "feat-a", MqStatus::Deferred, "conflict"),
            step("/work/feat-b", "feat-b", MqStatus::Landed, ""),
        ];
        record_cli_drain(&Config::default(), &db, &steps, &DriveOutcome::default());
        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 2);
        let hold_signature = hold_signature(MqStatus::Deferred, "feat-a").unwrap();
        assert!(unread.iter().any(|notification| {
            notification.kind == NotificationKind::QueueHeld
                && notification.worktree_path == "/work/feat-a"
                && notification.message.starts_with(&hold_signature)
        }));
        assert!(unread.iter().any(|notification| {
            notification.kind == NotificationKind::QueueLanded
                && notification.worktree_path == "/work/feat-b"
        }));
    }

    #[test]
    fn hold_dedupe_survives_a_fresh_process_state() {
        let db = Db::open_memory().unwrap();
        let config = Config::default();
        let steps = vec![step(
            "/work/feat-a",
            "feat-a",
            MqStatus::Deferred,
            "conflict",
        )];
        record_cli_drain(&config, &db, &steps, &DriveOutcome::default());
        record_cli_drain(&config, &db, &steps, &DriveOutcome::default());
        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 1);
        db.mark_notification_read(unread[0].id).unwrap();
        record_cli_drain(&config, &db, &steps, &DriveOutcome::default());
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
        assert_eq!(db.get_all_notifications(10).unwrap().len(), 2);
    }

    #[test]
    fn different_hold_state_is_not_deduped() {
        let db = Db::open_memory().unwrap();
        let config = Config::default();
        record_cli_drain(
            &config,
            &db,
            &[step(
                "/work/feat-a",
                "feat-a",
                MqStatus::Deferred,
                "conflict",
            )],
            &DriveOutcome::default(),
        );
        record_cli_drain(
            &config,
            &db,
            &[step(
                "/work/feat-a",
                "feat-a",
                MqStatus::GateFailed,
                "red build",
            )],
            &DriveOutcome::default(),
        );
        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 2);
        let deferred_signature = hold_signature(MqStatus::Deferred, "feat-a").unwrap();
        let gate_failed_signature = hold_signature(MqStatus::GateFailed, "feat-a").unwrap();
        assert!(
            unread
                .iter()
                .any(|notification| { notification.message.starts_with(&deferred_signature) })
        );
        assert!(
            unread
                .iter()
                .any(|notification| { notification.message.starts_with(&gate_failed_signature) })
        );
    }

    #[test]
    fn landed_step_can_be_recorded_again_after_reading() {
        let db = Db::open_memory().unwrap();
        let config = Config::default();
        let steps = [step("/work/feature", "feature", MqStatus::Landed, "")];

        record_cli_drain(&config, &db, &steps, &DriveOutcome::default());
        let first = db.get_all_notifications(10).unwrap();
        assert_eq!(first.len(), 1);
        db.mark_notification_read(first[0].id).unwrap();

        record_cli_drain(&config, &db, &steps, &DriveOutcome::default());

        let all = db.get_all_notifications(10).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn bookkeeping_notice_is_recorded_once() {
        let db = Db::open_memory().unwrap();
        let config = Config::default();
        let out = DriveOutcome {
            bookkeeping_failed: vec![RefAdvancedBookkeepingFailed {
                branch: "feature".into(),
                target: "main".into(),
                old_oid: "old".into(),
                new_oid: "new".into(),
                error: "database locked".into(),
            }],
            ..DriveOutcome::default()
        };
        record_cli_drain(&config, &db, &[], &out);
        record_cli_drain(&config, &db, &[], &out);
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
        assert_eq!(done_notifications(&out).len(), 1);
    }

    #[test]
    fn persistence_notice_is_recorded_again_after_the_previous_notice_was_read() {
        let db = Db::open_memory().unwrap();
        let config = Config::default();
        let out = DriveOutcome {
            persistence_errors: vec!["/wt/feat: database is locked".into()],
            ..DriveOutcome::default()
        };

        record_cli_drain(&config, &db, &[], &out);
        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 1);
        db.mark_notification_read(unread[0].id).unwrap();

        record_cli_drain(&config, &db, &[], &out);
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
        assert_eq!(db.get_all_notifications(10).unwrap().len(), 2);
    }

    #[test]
    fn hold_messages_start_with_their_signature() {
        for status in [MqStatus::Deferred, MqStatus::GateFailed] {
            let signature = hold_signature(status, "feature").unwrap();
            let (_, message) = step_notification(status, "feature", "reason").unwrap();
            assert!(message.starts_with(&signature), "{status:?}: {message}");
        }
        assert_eq!(hold_signature(MqStatus::Landed, "feature"), None);
    }

    #[test]
    fn needs_human_notification_is_one_bounded_line() {
        // A conflict the agent could not fix carries the same multi-line,
        // per-path detail as a deferred conflict; the inbox notice must stay
        // a single bounded headline like every other hold.
        let detail = format!("conflict in 2 path(s)\n{}", "src/a.rs\n".repeat(2_000));
        let (kind, message) = step_notification(MqStatus::NeedsHuman, "feat", &detail).unwrap();
        assert_eq!(kind, NotificationKind::QueueNeedsHuman);
        assert_eq!(
            message,
            "merge queue: feat needs a human — conflict in 2 path(s)"
        );

        let (_, message) =
            step_notification(MqStatus::NeedsHuman, "feat", &"x".repeat(5_000)).unwrap();
        assert!(message.chars().count() <= 270, "{}", message.len());
        assert!(message.ends_with('…'));
    }

    #[test]
    fn needs_human_notification_preserves_host_gate_label_after_truncation() {
        let detail = format!(
            "{} — {}",
            "x".repeat(250),
            crate::integrate::UNTRUSTED_GATE_LABEL
        );
        let (kind, message) = step_notification(MqStatus::NeedsHuman, "feat", &detail).unwrap();

        assert_eq!(kind, NotificationKind::QueueNeedsHuman);
        assert!(message.ends_with(crate::integrate::UNTRUSTED_GATE_LABEL));
        assert!(
            message.chars().count() <= 270,
            "{}",
            message.chars().count()
        );
        assert!(!message.contains('\n'));
    }

    #[test]
    fn step_notification_names_identity_drift_not_environment() {
        let detail = thegn_core::merge_identity_drift::candidate_drift_detail("r");
        let (_, message) = step_notification(MqStatus::AgentBlocked, "feat", &detail).unwrap();
        assert!(message.contains("identity changed since enqueue"));
        assert!(message.contains("re-enqueue"));
        assert!(!message.contains("environment/policy"));

        let (_, message) =
            step_notification(MqStatus::AgentBlocked, "feat", "sandbox floor not met").unwrap();
        assert!(message.contains("environment/policy, not a code verdict"));
    }

    #[test]
    fn step_notification_keeps_reenqueue_hint_after_truncating_long_drift_reason() {
        let reason = "registration changed ".repeat(30);
        let detail = thegn_core::merge_identity_drift::candidate_drift_detail(&reason);
        let (_, message) = step_notification(MqStatus::AgentBlocked, "feat", &detail).unwrap();

        assert!(
            message.ends_with(thegn_core::merge_identity_drift::REENQUEUE_SUFFIX),
            "the candidate drift notification must retain its re-enqueue instruction: {message}"
        );
        assert!(!message.contains(&reason));
    }

    #[test]
    fn json_drain_still_records() {
        let mut steps = Vec::new();
        let worktree = "/work/feature";
        let branch = "feature";
        let status = "landed";
        let detail = "";
        let fields = thegn_core::store::MergeStatusFields::default();
        let drive_step = DriveStep {
            worktree,
            branch,
            status,
            detail,
            fields: &fields,
        };
        assert!(!collect_step(&mut steps, &drive_step, true));
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].status, MqStatus::Landed);
    }
}
