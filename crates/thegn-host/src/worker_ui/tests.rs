//! Worker UI tests, driven by a scripted fake timeline. Snapshots are plain
//! text rows at 80x24 and 120x40.

use std::sync::Arc;
use std::time::Duration;

use thegn_core::db_workers::{CloudWorkerRow, WorkerEventRow};
use thegn_core::worker::{WorkerCaps, WorkerState};

use super::approvals::{ApprovalChoice, ApprovalItem};
use super::chip::{WorkerChip, WorkerFacts};
use super::notify::{NoticeTracker, WorkerNotice};
use super::pane::{PaneKey, WorkerPane};
use super::row::{RowExtras, WorkerRowView, fleet_header};
use super::transcript::WorkerTranscript;
use super::verbs::{Availability, WorkerCommand, WorkerVerb, availability, row_action};

fn all_caps() -> WorkerCaps {
    thegn_svc::worker::fake::all_caps()
}

fn ledger_row(state: WorkerState) -> CloudWorkerRow {
    CloudWorkerRow {
        id: "wk-0001".into(),
        env: "cloud".into(),
        provider: "fake-worker".into(),
        provider_account: "default".into(),
        provider_ref: Some("fake-0001".into()),
        worktree: "/work/build-host-1/thegn".into(),
        base_sha: "abc123".into(),
        state,
        waiting_approval: false,
        roster_id: Some(1),
        cost_usd: 0.42,
        events_cursor: None,
        collected: false,
        archived: false,
        cancel_pending: false,
        note: None,
        created_ms: 0,
        updated_ms: 0,
        billing: thegn_core::worker::BillingClass::Included,
        budget_usd: None,
        max_turns: None,
        timeout_ms: None,
        cost_reported_ms: None,
        branch: None,
    }
}

fn extras() -> RowExtras {
    RowExtras {
        model: Some("model-x".into()),
        budget_usd: Some(5.0),
        web_url: Some("https://provider.example/workers/fake-0001".into()),
        ..RowExtras::default()
    }
}

fn view(row: &CloudWorkerRow, caps: WorkerCaps) -> WorkerRowView {
    WorkerRowView::from_ledger(row, caps, extras())
}

fn ev(seq: i64, kind: &str, detail: &str) -> WorkerEventRow {
    WorkerEventRow {
        seq,
        provider_event_id: format!("ev-{seq:06}"),
        at_ms: seq * 1000,
        kind: kind.into(),
        detail: detail.into(),
        approval_id: None,
        approval_summary: None,
    }
}

fn approval(seq: i64, id: &str, summary: &str) -> WorkerEventRow {
    WorkerEventRow {
        approval_id: Some(id.into()),
        approval_summary: Some(summary.into()),
        ..ev(seq, "approval_requested", "")
    }
}

/// The scripted fake timeline every snapshot plays.
fn timeline() -> Vec<WorkerEventRow> {
    vec![
        ev(1, "state", "starting"),
        ev(2, "state", "running"),
        ev(3, "output", "Reading the repository layout."),
        ev(
            4,
            "output",
            "tool: bash cargo test -p thegn-core\ncompiling thegn-core\nrunning 12 tests\ntest a ... ok\ntest b ... ok\ntest result: ok. 12 passed",
        ),
        ev(5, "cost", "0.42"),
        ev(
            6,
            "output",
            "Using token ghp_abcdefghijklmnopqrstuvwxyz0123456789 to push.",
        ),
        approval(7, "req-1", "git push origin thegn/worker/branch"),
    ]
}

fn pane_at(state: WorkerState, waiting: bool) -> WorkerPane {
    let mut row = ledger_row(state);
    row.waiting_approval = waiting;
    let mut pane = WorkerPane::new(view(&row, all_caps()));
    pane.transcript.apply_all(&timeline());
    pane
}

fn snapshot(rows: &[String]) -> String {
    rows.iter()
        .map(|r| r.trim_end().to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_exact_size(rows: &[String], cols: usize, height: usize) {
    assert_eq!(rows.len(), height);
    for row in rows {
        assert_eq!(super::text::width(row), cols, "row {row:?}");
    }
}

#[test]
fn chip_labels_cover_every_state() {
    let labels: Vec<_> = [
        WorkerChip::Running,
        WorkerChip::Idle,
        WorkerChip::WaitingApproval,
        WorkerChip::PausedBudget,
        WorkerChip::Retrying,
        WorkerChip::ResultWaiting,
        WorkerChip::Done,
        WorkerChip::Failed,
        WorkerChip::Unknown,
    ]
    .iter()
    .map(|c| c.label())
    .collect();
    assert_eq!(
        labels,
        [
            "running",
            "idle",
            "waiting for approval",
            "paused: budget",
            "retrying",
            "result waiting",
            "done",
            "failed",
            "unknown"
        ]
    );
}

#[test]
fn chip_derivation_prefers_operator_actions_and_terminal_outcomes() {
    let base = WorkerFacts {
        state: Some(WorkerState::Running),
        has_results: true,
        ..WorkerFacts::default()
    };
    let chip = |f: WorkerFacts| f.chip();
    assert_eq!(chip(base.clone()), WorkerChip::Running);
    assert_eq!(
        chip(WorkerFacts {
            awaiting_input: true,
            ..base.clone()
        }),
        WorkerChip::Idle
    );
    assert_eq!(
        chip(WorkerFacts {
            retrying: true,
            waiting_approval: true,
            ..base.clone()
        }),
        WorkerChip::WaitingApproval
    );
    assert_eq!(
        chip(WorkerFacts {
            retrying: true,
            ..base.clone()
        }),
        WorkerChip::Retrying
    );
    assert_eq!(
        chip(WorkerFacts {
            state: Some(WorkerState::Failed),
            budget_paused: true,
            ..base.clone()
        }),
        WorkerChip::PausedBudget
    );
    assert_eq!(
        chip(WorkerFacts {
            state: Some(WorkerState::Completed),
            ..base.clone()
        }),
        WorkerChip::ResultWaiting
    );
    assert_eq!(
        chip(WorkerFacts {
            state: Some(WorkerState::Completed),
            collected: true,
            ..base.clone()
        }),
        WorkerChip::Done
    );
    assert_eq!(
        chip(WorkerFacts {
            state: Some(WorkerState::Failed),
            retrying: true,
            ..base.clone()
        }),
        WorkerChip::Failed
    );
    assert_eq!(
        chip(WorkerFacts {
            state: None,
            ..base
        }),
        WorkerChip::Unknown
    );
}

#[test]
fn budget_note_and_unbound_intent_map_to_their_chips() {
    let mut row = ledger_row(WorkerState::Running);
    row.note = Some("budget_exceeded: The worker request exceeds its configured budget.".into());
    assert_eq!(view(&row, all_caps()).chip, WorkerChip::PausedBudget);
    row.state = WorkerState::Failed;
    row.note = Some("failed: budget_exceeded mentioned in prose".into());
    assert_eq!(view(&row, all_caps()).chip, WorkerChip::Failed);

    let mut intent = ledger_row(WorkerState::Queued);
    intent.provider_ref = None;
    assert_eq!(view(&intent, all_caps()).chip, WorkerChip::Unknown);
}

#[test]
fn sidebar_and_fleet_rows_show_provider_model_chip_spend_and_badge() {
    let mut row = ledger_row(WorkerState::Completed);
    let ready = view(&row, all_caps());
    assert_eq!(
        ready.sidebar_line(50),
        "fake-worker/model-x  result waiting $0.42 [result]"
    );
    assert_eq!(super::text::width(&ready.sidebar_line(50)), 50);
    assert!(ready.fleet_line(80).ends_with("[result]"));
    // Narrow rows shrink the identity first and keep chip, spend and badge.
    assert_eq!(
        ready.sidebar_line(40),
        format!(
            "fake-work{} result waiting $0.42 [result]",
            crate::caps::active_glyphs().ellipsis
        )
    );
    row.collected = true;
    let collected = view(&row, all_caps());
    assert_eq!(
        snapshot(&[fleet_header(100), collected.fleet_line(100)]),
        "WORKER       PROVIDER     MODEL            STATE                SPEND         RESULT\n\
         wk-0001      fake-worker  model-x          done                 $0.42/$5.00   [collected]"
    );
}

#[test]
fn transcript_compacts_tool_calls_and_redacts_secrets() {
    let mut transcript = WorkerTranscript::default();
    transcript.apply_all(&timeline());
    let text: Vec<_> = transcript.lines().map(|l| l.text.clone()).collect();
    assert!(text.contains(&format!(
        "{} bash cargo test -p thegn-core (5 lines)",
        crate::caps::active_glyphs().arrow_right
    )));
    // Only the tail of the tool output is kept.
    assert!(!text.iter().any(|l| l.contains("compiling thegn-core")));
    assert!(text.contains(&"test result: ok. 12 passed".to_string()));
    assert!(
        !text.iter().any(|l| l.contains("ghp_abcdefghij")),
        "token leaked: {text:?}"
    );
    assert!(text.contains(&"Using token ***redacted*** to push.".to_string()));
}

#[test]
fn transcript_history_is_bounded_and_marks_dropped_lines() {
    let mut transcript = WorkerTranscript::with_capacity(5);
    let rows: Vec<_> = (1..=8)
        .map(|i| ev(i, "output", &format!("line {i}")))
        .collect();
    transcript.apply_all(&rows);
    assert_eq!(transcript.len(), 5);
    assert_eq!(transcript.dropped(), 3);
    let top = transcript.render(30, 4, 10);
    assert_eq!(
        top[0].trim_end(),
        format!(
            "{} 3 earlier lines dropped",
            crate::caps::active_glyphs().ellipsis
        )
    );
    assert_eq!(top[1].trim_end(), "line 4");
    let bottom = transcript.render(30, 2, 0);
    assert_eq!(snapshot(&bottom), "line 7\nline 8");
}

#[test]
fn reconnect_replay_does_not_duplicate_lines() {
    let mut transcript = WorkerTranscript::default();
    let events = timeline();
    assert_eq!(transcript.apply_all(&events[..4]), 4);
    let before = transcript.len();
    // A reconnect re-reads from an older cursor: overlapping rows are skipped.
    assert_eq!(transcript.apply_all(&events[2..]), 3);
    // A replay that renumbers sequences still dedupes by provider event id.
    let renumbered: Vec<_> = events
        .iter()
        .map(|e| WorkerEventRow {
            seq: e.seq + 100,
            ..e.clone()
        })
        .collect();
    assert_eq!(transcript.apply_all(&renumbered), 0);
    let mut fresh = WorkerTranscript::default();
    fresh.apply_all(&events);
    assert_eq!(transcript.len(), fresh.len());
    assert!(transcript.len() > before);
    assert_eq!(transcript.cursor(), 107);
}

#[test]
fn input_line_sends_and_esc_interrupts_when_allowed() {
    let mut pane = pane_at(WorkerState::Running, false);
    let transcript_len = pane.transcript.len();
    for ch in "run the tests".chars() {
        assert_eq!(pane.handle_key(PaneKey::Char(ch)), None);
    }
    assert_eq!(
        pane.handle_key(PaneKey::Enter),
        Some(WorkerCommand::Send {
            worker: "wk-0001".into(),
            message: "run the tests".into()
        })
    );
    assert_eq!(pane.input(), "run the tests");
    assert_eq!(pane.transcript.len(), transcript_len);
    pane.command_result(
        &WorkerCommand::Send {
            worker: "wk-0001".into(),
            message: "run the tests".into(),
        },
        Err("provider unavailable".into()),
    );
    assert_eq!(pane.input(), "run the tests");
    assert_eq!(pane.transcript.len(), transcript_len);
    pane.command_result(
        &WorkerCommand::Send {
            worker: "wk-0001".into(),
            message: "run the tests".into(),
        },
        Ok(()),
    );
    assert_eq!(pane.input(), "");
    assert_eq!(pane.transcript.len(), transcript_len + 1);
    assert_eq!(
        pane.transcript.lines().last().map(|l| l.text.as_str()),
        Some("> run the tests")
    );
    assert_eq!(
        pane.handle_key(PaneKey::Esc),
        Some(WorkerCommand::Interrupt {
            worker: "wk-0001".into()
        })
    );
    assert_eq!(
        pane.handle_key(PaneKey::OpenOnProvider),
        Some(WorkerCommand::OpenUrl {
            url: "https://provider.example/workers/fake-0001".into()
        })
    );
}

#[test]
fn disabled_verbs_say_why_from_worker_caps() {
    let caps = WorkerCaps::SPAWN
        .union(WorkerCaps::STATUS)
        .union(WorkerCaps::CANCEL);
    let mut row = WorkerRowView::from_ledger(
        &ledger_row(WorkerState::Running),
        caps,
        RowExtras::default(),
    );
    let mut pane = WorkerPane::new(row.clone());
    assert_eq!(pane.handle_key(PaneKey::Char('x')), None);
    assert_eq!(
        pane.status(),
        Some("send unavailable: provider does not accept messages")
    );
    assert_eq!(pane.handle_key(PaneKey::Esc), None);
    assert_eq!(
        pane.status(),
        Some("interrupt unavailable: provider cannot interrupt a worker")
    );
    assert_eq!(pane.handle_key(PaneKey::OpenOnProvider), None);
    assert_eq!(
        pane.status(),
        Some("open on provider unavailable: provider has no web page for this worker")
    );
    assert_eq!(
        availability(WorkerVerb::Approve, &row),
        Availability::Disabled("provider has no approvals")
    );
    assert_eq!(
        availability(WorkerVerb::Collect, &row),
        Availability::Disabled("provider returns no results")
    );
    assert_eq!(
        availability(WorkerVerb::RaiseBudget, &row),
        Availability::Disabled("provider cannot raise a worker budget")
    );
    row.state = None;
    assert_eq!(
        availability(WorkerVerb::Cancel, &row),
        Availability::Disabled("worker state is unknown")
    );
}

#[test]
fn row_actions_collect_cancel_and_raise_budget() {
    let done = view(&ledger_row(WorkerState::Completed), all_caps());
    assert_eq!(
        row_action(WorkerVerb::Collect, &done),
        Ok(WorkerCommand::Collect {
            worker: "wk-0001".into()
        })
    );
    assert_eq!(
        row_action(WorkerVerb::Cancel, &done),
        Err("worker has finished")
    );
    let running = view(&ledger_row(WorkerState::Running), all_caps());
    assert_eq!(
        row_action(WorkerVerb::Collect, &running),
        Err("worker has not completed")
    );
    assert_eq!(
        row_action(WorkerVerb::Cancel, &running),
        Ok(WorkerCommand::Cancel {
            worker: "wk-0001".into()
        })
    );
    assert_eq!(
        row_action(WorkerVerb::RaiseBudget, &running),
        Ok(WorkerCommand::RaiseBudget {
            worker: "wk-0001".into(),
            budget_usd: 10.0
        })
    );
    let mut paused = ledger_row(WorkerState::Running);
    paused.note = Some("budget_exceeded: over budget".into());
    paused.cost_usd = 7.5;
    let paused = view(&paused, all_caps());
    assert_eq!(
        row_action(WorkerVerb::RaiseBudget, &paused),
        Ok(WorkerCommand::RaiseBudget {
            worker: "wk-0001".into(),
            budget_usd: 12.5
        })
    );
    for verb in WorkerVerb::ROW_ACTIONS {
        assert!(WorkerVerb::ALL.contains(&verb));
    }
}

#[test]
fn approval_round_trip_through_workers_approve() {
    let item = ApprovalItem::from_open(
        "wk-0001",
        "fake-worker",
        &[(
            "req-1".into(),
            "git push https://user:hunter2@example.com/repo.git HEAD".into(),
        )],
    )
    .remove(0);
    assert!(!item.command.contains("hunter2"));
    assert!(item.command.starts_with("git push https://"));
    let rendered = item.render(60);
    assert_eq!(rendered[0].trim_end(), "fake-worker wants to run (wk-0001)");
    assert!(rendered[1].starts_with("  $ git push https://"));
    assert_eq!(
        rendered.last().map(|r| r.trim_end()),
        Some("  [a] Allow   [d] Deny")
    );
    let allow = item.resolve(ApprovalItem::choice_for_key('a').expect("allow key"));
    assert_eq!(
        allow,
        WorkerCommand::Approve {
            worker: "wk-0001".into(),
            request_id: "req-1".into(),
            allow: true
        }
    );
    assert_eq!(allow.capability(), Some("workers.approve"));
    assert_eq!(
        item.resolve(ApprovalChoice::Deny),
        WorkerCommand::Approve {
            worker: "wk-0001".into(),
            request_id: "req-1".into(),
            allow: false
        }
    );
    assert_eq!(ApprovalItem::choice_for_key('x'), None);
    assert_eq!(item.source_ref(), "worker:wk-0001:approval:req-1");
}

#[tokio::test]
async fn approval_round_trip_against_the_fake_provider() {
    use thegn_svc::worker::{EventKind, WorkerLedger, WorkerRuntime, provider_for};
    let provider = provider_for("fake-worker", true).expect("fake provider on dev");
    let ledger = WorkerLedger::in_memory().expect("ledger");
    let runtime = WorkerRuntime::new_for_env(ledger.clone(), provider, "cloud");
    let spec = thegn_core::worker::WorkerSpec {
        env: "cloud".into(),
        prompt: "p".into(),
        model: None,
        effort: None,
        budget_usd: None,
        bundle_ref: None,
        output_branch: None,
        billing: thegn_core::worker::BillingClass::Included,
        max_turns: None,
        timeout_secs: None,
    };
    let id = runtime
        .spawn("cloud", spec, "/work/build-host-1/thegn", "abc", "THE-1")
        .await
        .expect("spawn");
    let reference = ledger
        .get(&id)
        .await
        .expect("get")
        .and_then(|r| r.provider_ref)
        .expect("bound");
    let encoded = thegn_svc::worker::events::encode(&thegn_svc::worker::ProviderEvent {
        id: "ev-approval".into(),
        at_ms: 1,
        kind: EventKind::ApprovalRequested {
            request_id: "req-9".into(),
            command: "rm -rf target".into(),
        },
    });
    ledger
        .append_events(&id, vec![encoded], None)
        .await
        .expect("append");
    let open = ledger.open_approvals(&id).await.expect("open approvals");
    let item = ApprovalItem::from_open(&id, "fake-worker", &open).remove(0);
    assert_eq!(item.command, "rm -rf target");
    let WorkerCommand::Approve {
        worker,
        request_id,
        allow,
    } = item.resolve(ApprovalChoice::Allow)
    else {
        panic!("approve command");
    };
    runtime
        .approve(&worker, &request_id, allow)
        .await
        .expect("workers.approve reaches the provider");
    runtime
        .poll_once(&id)
        .await
        .expect("provider resolution is recorded");
    assert!(
        ledger
            .open_approvals(&id)
            .await
            .expect("resolved inbox")
            .is_empty()
    );
    assert!(matches!(
        runtime.approve(&worker, &request_id, false).await,
        Err(thegn_svc::worker::WorkerOpError::ApprovalNotPending { .. })
    ));
    assert!(!reference.is_empty());
}

#[test]
fn notifications_fire_once_on_transitions_and_not_after_reconnect() {
    let mut tracker = NoticeTracker::default();
    let running = view(&ledger_row(WorkerState::Running), all_caps());
    assert_eq!(tracker.observe(&running), None);
    let mut waiting_row = ledger_row(WorkerState::Running);
    waiting_row.waiting_approval = true;
    let waiting = view(&waiting_row, all_caps());
    assert_eq!(
        tracker.observe(&waiting),
        Some(WorkerNotice::ApprovalNeeded)
    );
    assert_eq!(tracker.observe(&waiting), None, "held condition repeats");
    let mut budget_row = ledger_row(WorkerState::Running);
    budget_row.note = Some("budget_exceeded: over".into());
    let budget = view(&budget_row, all_caps());
    assert_eq!(tracker.observe(&budget), Some(WorkerNotice::BudgetPaused));
    let done = view(&ledger_row(WorkerState::Completed), all_caps());
    assert_eq!(tracker.observe(&done), Some(WorkerNotice::ResultReady));
    let failed = view(&ledger_row(WorkerState::Failed), all_caps());
    assert_eq!(tracker.observe(&failed), Some(WorkerNotice::Failed));
    assert_eq!(
        WorkerNotice::Failed.kind(),
        thegn_core::notification::NotificationKind::AgentFailed
    );
    assert_eq!(
        WorkerNotice::ResultReady.message(&done),
        "Worker wk-0001 (fake-worker/model-x) finished; result ready"
    );
    // A re-attached UI seeds the current chips and stays quiet.
    let mut reattached = NoticeTracker::default();
    reattached.seed([&done]);
    assert_eq!(reattached.observe(&done), None);
}

#[test]
fn pane_snapshot_80x24() {
    let pane = pane_at(WorkerState::Running, true);
    let rows = pane.render(80, 24);
    assert_exact_size(&rows, 80, 24);
    let glyphs = crate::caps::active_glyphs();
    let line = glyphs.box_h;
    let vertical = glyphs.box_v;
    let mut expected = vec![
        format!(
            "wk-0001 fake-worker/model-x{}waiting for approval $0.42/$5.00",
            " ".repeat(21)
        ),
        line.repeat(80),
    ];
    expected.extend(std::iter::repeat_n(String::new(), 11));
    expected.extend([
        format!("{} starting", glyphs.middot),
        format!("{} running", glyphs.middot),
        "Reading the repository layout.".to_string(),
        format!(
            "{} bash cargo test -p thegn-core (5 lines)",
            glyphs.arrow_right
        ),
        format!("  {vertical} test a ... ok"),
        format!("  {vertical} test b ... ok"),
        format!("  {vertical} test result: ok. 12 passed"),
        "Using token ***redacted*** to push.".to_string(),
        "? approval needed: git push origin thegn/worker/branch".to_string(),
        format!(
            "{line} Enter send {middot} Esc interrupt {middot} ^O open on provider",
            middot = glyphs.middot
        ),
        ">".to_string(),
    ]);
    assert_eq!(snapshot(&rows), expected.join("\n"));
}

#[test]
fn pane_snapshot_120x40() {
    let mut pane = pane_at(WorkerState::Completed, false);
    let caps = WorkerCaps::SPAWN
        .union(WorkerCaps::STATUS)
        .union(WorkerCaps::RESULTS);
    pane.row = view(&ledger_row(WorkerState::Completed), caps);
    pane.transcript.apply_all(&[
        ev(8, "approval_resolved", ""),
        ev(
            9,
            "artifact",
            "patch.diff\ntext/x-diff\nbundle://fake/result",
        ),
        ev(10, "state", "completed"),
    ]);
    let rows = pane.render(120, 40);
    assert_exact_size(&rows, 120, 40);
    let glyphs = crate::caps::active_glyphs();
    let line = glyphs.box_h;
    let vertical = glyphs.box_v;
    let mut expected: Vec<String> = vec![
        format!(
            "wk-0001 fake-worker/model-x{}result waiting $0.42/$5.00 [result]",
            " ".repeat(58)
        ),
        line.repeat(120),
    ];
    expected.extend(std::iter::repeat_n(String::new(), 24));
    expected.extend([
        format!("{} starting", glyphs.middot),
        format!("{} running", glyphs.middot),
        "Reading the repository layout.".to_string(),
        format!(
            "{} bash cargo test -p thegn-core (5 lines)",
            glyphs.arrow_right
        ),
        format!("  {vertical} test a ... ok"),
        format!("  {vertical} test b ... ok"),
        format!("  {vertical} test result: ok. 12 passed"),
        "Using token ***redacted*** to push.".to_string(),
        "? approval needed: git push origin thegn/worker/branch".to_string(),
        format!("{} approval resolved", glyphs.check),
        format!("{} result: patch.diff (text/x-diff)", glyphs.diamond_filled),
        format!("{} completed", glyphs.middot),
        format!("{line} ^O open on provider"),
        "(send disabled: provider does not accept messages)".to_string(),
    ]);
    assert_eq!(snapshot(&rows), expected.join("\n"));
}

#[tokio::test]
async fn relay_streams_new_rows_and_resumes_from_the_cursor() {
    use super::source::{RelayConfig, WorkerPaneEvent, spawn_relay};
    use thegn_svc::worker::{EventKind, ProviderEvent, WorkerLedger};

    let ledger = WorkerLedger::in_memory().expect("ledger");
    ledger
        .begin(
            "wk-0001",
            "cloud",
            "fake-worker",
            "default",
            "/work/build-host-1/thegn",
            "abc",
            "THE-1",
        )
        .await
        .expect("begin");
    let append = |ids: &[&str]| {
        let events: Vec<_> = ids
            .iter()
            .map(|id| {
                thegn_svc::worker::events::encode(&ProviderEvent {
                    id: (*id).into(),
                    at_ms: 1,
                    kind: EventKind::Output(format!("out {id}")),
                })
            })
            .collect();
        let ledger = ledger.clone();
        async move { ledger.append_events("wk-0001", events, None).await }
    };
    append(&["a", "b"]).await.expect("append");

    let wake = Arc::new(tokio::sync::Notify::new());
    let config = RelayConfig {
        wake: Arc::clone(&wake),
        fallback: Duration::from_secs(3600),
    };
    let mut transcript = WorkerTranscript::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(super::source::CHANNEL_CAPACITY);
    let cancel = tokio_util::sync::CancellationToken::new();
    let source: Arc<dyn super::source::WorkerEventSource> = Arc::new(ledger.clone());
    let relay = spawn_relay(
        Arc::clone(&source),
        "wk-0001".into(),
        transcript.cursor(),
        config.clone(),
        tx,
        cancel.clone(),
    );
    let Some(WorkerPaneEvent::Events(rows)) = rx.recv().await else {
        panic!("first batch");
    };
    assert_eq!(transcript.apply_all(&rows), 2);

    // Drop the connection, append (with an overlapping replay), reconnect
    // from the transcript's cursor: only the new row arrives.
    cancel.cancel();
    relay.await.expect("relay stopped");
    append(&["b", "c"]).await.expect("append overlap");
    let (tx, mut rx) = tokio::sync::mpsc::channel(super::source::CHANNEL_CAPACITY);
    let cancel = tokio_util::sync::CancellationToken::new();
    let relay = spawn_relay(
        source,
        "wk-0001".into(),
        transcript.cursor(),
        config,
        tx,
        cancel.clone(),
    );
    let Some(WorkerPaneEvent::Events(rows)) = rx.recv().await else {
        panic!("resumed batch");
    };
    assert_eq!(transcript.apply_all(&rows), 1);
    let text: Vec<_> = transcript.lines().map(|l| l.text.clone()).collect();
    assert_eq!(text, ["out a", "out b", "out c"]);
    wake.notify_one();
    cancel.cancel();
    relay.await.expect("relay stopped");
}

#[tokio::test]
async fn relay_backpressures_slow_consumers_and_exits_when_receiver_drops() {
    use super::source::{RelayConfig, WorkerPaneEvent, spawn_relay};
    use thegn_svc::worker::{EventKind, ProviderEvent, WorkerLedger};

    let ledger = WorkerLedger::in_memory().expect("ledger");
    ledger
        .begin(
            "wk-0001",
            "cloud",
            "fake-worker",
            "default",
            "/work/build-host-1/thegn",
            "abc",
            "THE-1",
        )
        .await
        .expect("begin");
    let events = (0..80)
        .map(|n| {
            thegn_svc::worker::events::encode(&ProviderEvent {
                id: format!("slow-{n}"),
                at_ms: n,
                kind: EventKind::Output(if n == 0 {
                    "x".repeat(super::transcript::PROVIDER_EVENT_BYTES * 4)
                } else {
                    "small event".into()
                }),
            })
        })
        .collect();
    ledger
        .append_events("wk-0001", events, None)
        .await
        .expect("large events appended");

    let (tx, mut rx) = tokio::sync::mpsc::channel(super::source::CHANNEL_CAPACITY);
    let source: Arc<dyn super::source::WorkerEventSource> = Arc::new(ledger);
    let relay = spawn_relay(
        source,
        "wk-0001".into(),
        0,
        RelayConfig {
            wake: Arc::new(tokio::sync::Notify::new()),
            fallback: Duration::from_secs(3600),
        },
        tx,
        tokio_util::sync::CancellationToken::new(),
    );
    let mut relay = relay;
    tokio::time::timeout(Duration::from_secs(1), async {
        while rx.len() < super::source::CHANNEL_CAPACITY {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("relay fills only the bounded channel while the pane is slow");
    assert_eq!(rx.len(), super::source::CHANNEL_CAPACITY);
    let Some(WorkerPaneEvent::Events(rows)) = rx.try_recv().ok() else {
        panic!("bounded relay batch");
    };
    assert!(
        rows.iter()
            .all(|row| row.detail.len() <= super::transcript::PROVIDER_EVENT_BYTES + 32)
    );
    drop(rx);
    tokio::time::timeout(Duration::from_secs(1), &mut relay)
        .await
        .expect("dropped receiver closes relay")
        .expect("relay task completes");
}

#[test]
fn display_redaction_masks_bare_tokens_and_keeps_prose() {
    let out = super::text::redact(
        "use ghp_abcdefghijklmnopqrstuvwxyz0123 or \"sk-ant-api03-abcdefghijklmnop\" not ghp_short or risk-ant-eater",
    );
    assert_eq!(
        out,
        "use ***redacted*** or ***redacted*** not ghp_short or risk-ant-eater"
    );
    assert_eq!(
        super::text::redact("line one\n  line two"),
        "line one\n  line two"
    );
}

#[test]
fn artifact_metadata_is_redacted_and_hostile_display_text_is_escaped() {
    let row = ev(
        1,
        "artifact",
        "output.diff\nmedia=ghp_abcdefghijklmnopqrstuvwxyz0123456789\nbundle://fake/result",
    );
    let mut transcript = WorkerTranscript::default();
    transcript.apply(&row);
    let artifact = transcript.lines().last().expect("artifact line");
    assert!(!artifact.text.contains("ghp_"));
    assert!(artifact.text.contains("***redacted***"));

    let hostile = format!("row\tvalue\n{}", '\u{1b}');
    let fitted = super::text::fit(&hostile, 40);
    assert!(fitted.chars().all(|ch| !ch.is_control()));
    assert!(fitted.contains("\\u{9}"));
    assert!(fitted.contains("\\u{a}"));
    assert!(fitted.contains("\\u{1b}"));
    assert_eq!(super::text::width(&fitted), 40);
    let spread = super::text::spread(&hostile, "right", 40);
    assert!(spread.chars().all(|ch| !ch.is_control()));
    assert_eq!(super::text::width(&spread), 40);
}

#[test]
fn transcript_bounds_provider_event_and_line_bytes() {
    let mut transcript = WorkerTranscript::default();
    transcript.apply(&ev(
        1,
        "output",
        // Spaced, so the event cut has a word boundary to stop at.
        &"x ".repeat(super::transcript::PROVIDER_EVENT_BYTES * 2),
    ));
    let line = transcript.lines().last().expect("bounded output line");
    assert!(line.text.len() <= super::transcript::TRANSCRIPT_LINE_BYTES);
    assert!(line.text.ends_with(crate::caps::active_glyphs().ellipsis));
}

#[test]
fn approval_command_keeps_spacing_and_escapes_ambiguous_controls() {
    let command = "git\tpush\n\nsecret token=ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    let item = ApprovalItem::from_open(
        "wk-0001",
        "fake-worker",
        &[("req-1".into(), command.into())],
    )
    .remove(0);
    assert_eq!(item.command, "git\tpush\n\nsecret token=***redacted***");
    let rendered = item.render(80).join("\n");
    assert!(rendered.contains("git\\u{9}push"));
    assert!(rendered.contains("secret token=***redacted***"));
}
