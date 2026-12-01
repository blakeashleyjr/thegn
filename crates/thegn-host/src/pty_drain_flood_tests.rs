use std::cell::Cell;
use std::time::{Duration, Instant};

use super::{PtyBacklog, drain_backlog_work};
use crate::loop_policy::{BACKLOG_HIGH_WATER, FrameInputs, MAX_SLICE, decide_frame, drain_budget};
use crate::render_plan::{Damage, Overlays, RenderPlan};
use thegn_core::log::parser::{LogLevel, ParsedLog};
use thegn_svc::log::ingress::LogIngress;

const HUGE_DEADLINE: Duration = Duration::from_secs(24 * 60 * 60);

#[test]
fn production_flood_keeps_a_quiet_pane_ordered_and_bounded_in_passes() {
    let mut backlog = PtyBacklog::default();
    let quiet = b"quiet pane\n".to_vec();
    let normal_budget = drain_budget(false).max_bytes;
    backlog.push(1, vec![b'f'; normal_budget * 2]);
    backlog.push(2, quiet.clone());

    let mut fed = Vec::new();
    let max_passes = 4;
    for pass_number in 0..max_passes {
        // Keep producing flood output while the quiet pane is waiting.
        backlog.push(1, vec![b'f'; MAX_SLICE]);
        drain_backlog_work(
            &mut backlog,
            drain_budget(false).max_bytes,
            HUGE_DEADLINE,
            Instant::now(),
            |id, slice, _| fed.push((pass_number, id, slice.to_vec())),
            || false,
        );
    }

    let mut quiet_fed = Vec::new();
    let mut quiet_pass = None;
    for (pass_number, id, slice) in fed {
        if id == 2 {
            if quiet_pass.is_none() {
                quiet_pass = Some(pass_number);
            }
            quiet_fed.extend_from_slice(&slice);
        }
    }
    assert!(quiet_pass.is_some_and(|pass| pass < max_passes));
    assert_eq!(quiet_fed, quiet);
}

#[test]
fn production_flood_preemption_preserves_work_for_a_later_pass() {
    let mut backlog = PtyBacklog::default();
    let input_budget = drain_budget(true).max_bytes;
    backlog.push(7, vec![b'x'; input_budget + MAX_SLICE]);

    let fed_bytes = Cell::new(0usize);
    let input_polls = Cell::new(0usize);
    let first = drain_backlog_work(
        &mut backlog,
        input_budget,
        HUGE_DEADLINE,
        Instant::now(),
        |_, slice, _| fed_bytes.set(fed_bytes.get() + slice.len()),
        || {
            input_polls.set(input_polls.get() + 1);
            fed_bytes.get() > 0
        },
    );

    assert!(first.preempted);
    assert_eq!(fed_bytes.get(), input_budget);
    assert_eq!(input_polls.get(), 1);
    assert!(
        backlog.has_work(),
        "preemption must leave the wake-worthy tail"
    );

    let later = drain_backlog_work(
        &mut backlog,
        drain_budget(false).max_bytes,
        HUGE_DEADLINE,
        Instant::now(),
        |_, _, _| {},
        || false,
    );
    assert!(!later.preempted);
    assert!(
        !backlog.has_work(),
        "a later input-free pass drains the tail"
    );
}

#[test]
fn production_flood_makes_budget_derived_progress_across_passes() {
    let mut backlog = PtyBacklog::default();
    let passes = 4;
    let normal_budget = drain_budget(false).max_bytes;
    backlog.push(3, vec![b'f'; normal_budget * passes]);

    let mut fed = 0usize;
    for _ in 0..passes {
        drain_backlog_work(
            &mut backlog,
            drain_budget(false).max_bytes,
            HUGE_DEADLINE,
            Instant::now(),
            |_, slice, _| fed += slice.len(),
            || false,
        );
    }

    let lower_bound = (0..passes)
        .map(|_| drain_budget(false).max_bytes)
        .sum::<usize>();
    assert!(fed >= lower_bound);
}

#[test]
fn production_flood_writer_stall_model_keeps_backlog_within_one_chunk() {
    let mut backlog = PtyBacklog::default();
    let chunk = vec![b'f'; MAX_SLICE];

    while backlog.total < BACKLOG_HIGH_WATER {
        backlog.push(5, chunk.clone());
        assert!(backlog.total <= BACKLOG_HIGH_WATER + chunk.len());
    }

    assert!(backlog.total >= BACKLOG_HIGH_WATER);
    assert!(backlog.total <= BACKLOG_HIGH_WATER + chunk.len());
}

#[test]
fn production_flood_preserves_exit_tail_and_retires_once_after_preemption() {
    let mut backlog = PtyBacklog::default();
    let normal_budget = drain_budget(false).max_bytes;
    let flood = vec![b'f'; normal_budget * 2];
    let tail = vec![b't'; MAX_SLICE + 7];
    backlog.push(1, flood.clone());
    backlog.push(2, tail.clone());
    backlog.pending_exit(2, Some(42));
    backlog.pending_exit(2, Some(99));

    let input_budget = drain_budget(true).max_bytes;
    let fed_after_first = Cell::new(0usize);
    let mut fed = Vec::new();
    let first = drain_backlog_work(
        &mut backlog,
        input_budget,
        HUGE_DEADLINE,
        Instant::now(),
        |id, slice, _| {
            fed_after_first.set(fed_after_first.get() + slice.len());
            fed.push((id, slice.to_vec()));
        },
        || fed_after_first.get() > 0,
    );
    assert!(first.preempted);
    assert!(first.completed_exits.is_empty());
    assert!(backlog.has_work());
    assert_eq!(fed[0].0, 1, "the flood is ahead of the queued exit tail");

    let mut completed = first.completed_exits;
    while backlog.has_work() {
        let pass = drain_backlog_work(
            &mut backlog,
            drain_budget(false).max_bytes,
            HUGE_DEADLINE,
            Instant::now(),
            |id, slice, _| fed.push((id, slice.to_vec())),
            || false,
        );
        completed.extend(pass.completed_exits);
    }

    let mut flood_fed = Vec::new();
    let mut tail_fed = Vec::new();
    for (id, slice) in fed {
        if id == 1 {
            flood_fed.extend_from_slice(&slice);
        } else if id == 2 {
            tail_fed.extend_from_slice(&slice);
        }
    }
    assert_eq!(flood_fed, flood);
    assert_eq!(tail_fed, tail);
    assert_eq!(completed, vec![(2, Some(42))]);
    assert!(!backlog.has_work());
}

#[test]
fn production_flood_with_spent_deadline_makes_no_progress_but_keeps_work() {
    let mut backlog = PtyBacklog::default();
    backlog.push(8, vec![b'x'; MAX_SLICE]);
    let before = backlog.total;
    let started = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("test instant supports subtraction");
    let fed = Cell::new(0usize);

    let pass = drain_backlog_work(
        &mut backlog,
        drain_budget(false).max_bytes,
        Duration::ZERO,
        started,
        |_, slice, _| fed.set(fed.get() + slice.len()),
        || false,
    );

    assert_eq!(fed.get(), 0);
    assert!(pass.fed_panes.is_empty());
    assert_eq!(backlog.total, before);
    assert!(backlog.has_work());
}

/// Cross-boundary host-loop regression: a busy pane, a quiet pane and a
/// delayed background completion share bounded turns. This composes the same
/// production seams used by `run`: lossless ingress admission, PTY backlog
/// parsing, the frame gate and damage planner. Clocks and producer ordering
/// are logical; the test has no machine-dependent latency threshold.
#[test]
fn integrated_flood_completion_and_render_boundaries_keep_progress_and_wakes() {
    use crate::ingress_budget::{
        IterationBudget, LOOP_DEADLINE, WORKSPACE_CLONE_SOURCE, take_batch,
    };
    use std::sync::mpsc;

    let start = Instant::now();
    let (producer, mut completion_rx) = tokio::sync::mpsc::unbounded_channel();
    for seq in 0..WORKSPACE_CLONE_SOURCE.limits.max_msgs * 2 {
        producer.send(seq).expect("completion receiver is live");
    }

    let mut ingress_rotation = 0;
    let mut budget = IterationBudget::new(start, LOOP_DEADLINE, false);
    let (first, more) = take_batch(
        &mut completion_rx,
        WORKSPACE_CLONE_SOURCE,
        &mut budget,
        &mut ingress_rotation,
        || start,
    );
    assert_eq!(first.len(), WORKSPACE_CLONE_SOURCE.limits.max_msgs);
    assert!(more, "retained completion work must request continuation");

    // Retained work must continue on the next bounded turn without a new
    // producer event. This is the handoff that prevents a capped drain from
    // parking while its receiver is still non-empty.
    let (continued, still_more) = take_batch(
        &mut completion_rx,
        WORKSPACE_CLONE_SOURCE,
        &mut IterationBudget::new(start, LOOP_DEADLINE, false),
        &mut ingress_rotation,
        || start,
    );
    assert_eq!(continued.first(), Some(&32));
    assert!(still_more);
    let mut seen = first;
    seen.extend(continued);
    while !completion_rx.is_empty() {
        let (batch, pending) = take_batch(
            &mut completion_rx,
            WORKSPACE_CLONE_SOURCE,
            &mut IterationBudget::new(start, LOOP_DEADLINE, false),
            &mut ingress_rotation,
            || start,
        );
        seen.extend(batch);
        if !pending {
            break;
        }
    }
    assert_eq!(seen, (0..64).collect::<Vec<_>>());

    // Now complete a genuinely delayed background operation while the loop
    // is between turns. A rendezvous gate makes the ordering deterministic:
    // the worker cannot publish until the host-side fixture opens the gate.
    // The producer's wake is observed before the next receive/budget turn.
    let (release_tx, release_rx) = mpsc::sync_channel(0);
    let (completion_wake_tx, completion_wake_rx) = mpsc::channel();
    let delayed_producer = std::thread::spawn(move || {
        release_rx
            .recv()
            .expect("host fixture releases delayed worker");
        producer
            .send(999)
            .expect("completion receiver is still live");
        completion_wake_tx
            .send(())
            .expect("host wake receiver is still live");
    });
    release_tx.send(()).expect("delayed worker is waiting");
    completion_wake_rx
        .recv()
        .expect("background completion must wake the host loop");
    delayed_producer
        .join()
        .expect("background completion worker must finish");
    let (delayed, delayed_more) = take_batch(
        &mut completion_rx,
        WORKSPACE_CLONE_SOURCE,
        &mut IterationBudget::new(start, LOOP_DEADLINE, false),
        &mut ingress_rotation,
        || start,
    );
    assert_eq!(delayed, vec![999]);
    assert!(!delayed_more);
    seen.extend(delayed);
    assert_eq!(
        seen,
        (0..64).chain(std::iter::once(999)).collect::<Vec<_>>()
    );

    // Exercise all eight production budget descriptors through the shared
    // admission helper. This checks their caps, lossless retention, FIFO order
    // and continuation signal, but does not substitute for concrete payload
    // handler call-site cases.
    for source in [
        crate::ingress_budget::REFRESH_SOURCE,
        WORKSPACE_CLONE_SOURCE,
        crate::ingress_budget::MERGE_DRIVE_SOURCE,
        crate::ingress_budget::PR_QUEUE_SOURCE,
        crate::ingress_budget::WIZARD_CREATE_SOURCE,
        crate::ingress_budget::SHARE_SOURCE,
        crate::ingress_budget::FORWARD_SOURCE,
        crate::ingress_budget::HOST_UI_SOURCE,
    ] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let count = source.limits.max_msgs * 2;
        for seq in 0..count {
            tx.send(seq as u32).expect("producer channel is live");
        }
        let (batch, more) = take_batch(
            &mut rx,
            source,
            &mut IterationBudget::new(start, LOOP_DEADLINE, false),
            &mut ingress_rotation,
            || start,
        );
        assert_eq!(batch.len(), source.limits.max_msgs);
        assert!(
            more,
            "{} must retain work and request continuation",
            source.limits.max_msgs
        );
        let (tail, more) = take_batch(
            &mut rx,
            source,
            &mut IterationBudget::new(start, LOOP_DEADLINE, false),
            &mut ingress_rotation,
            || start,
        );
        assert!(!more);
        assert_eq!(
            batch.into_iter().chain(tail).collect::<Vec<_>>(),
            (0..count as u32).collect::<Vec<_>>()
        );
    }

    // The PTY parser work is fed under its real aggregate budget. A quiet
    // source must receive a slice while the continuous source retains a tail.
    let mut backlog = PtyBacklog::default();
    let flood = vec![b'f'; drain_budget(false).max_bytes * 2];
    let quiet = b"quiet-completion\n".to_vec();
    let late = b"producer-arrived-during-drain\n".to_vec();
    backlog.push(1, flood.clone());
    backlog.push(2, quiet.clone());
    let (wake_tx, wake_rx) = mpsc::channel();
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(1);
    let producer_arrived = Cell::new(false);
    let mut fed = Vec::new();
    let mut aggregate = 0usize;
    for _ in 0..4 {
        let pass = drain_backlog_work(
            &mut backlog,
            drain_budget(false).max_bytes,
            HUGE_DEADLINE,
            Instant::now(),
            |id, bytes, _| {
                aggregate += bytes.len();
                fed.push((id, bytes.to_vec()));
                if id == 1 && !producer_arrived.replace(true) {
                    event_tx
                        .try_send(crate::pane::PaneEvent::Output(3, late.clone()))
                        .expect("late PTY output fits the bounded fixture channel");
                    wake_tx.send(()).expect("loop wake receiver is live");
                }
            },
            || false,
        );
        assert!(!pass.preempted);
        if let Ok(crate::pane::PaneEvent::Output(id, bytes)) = event_rx.try_recv() {
            backlog.push(id, bytes);
        }
        if !backlog.has_work() {
            break;
        }
    }
    assert!(
        !backlog.has_work(),
        "bounded turns must finish retained PTY work"
    );
    assert_eq!(aggregate, flood.len() + quiet.len() + late.len());
    let mut quiet_seen = Vec::new();
    let mut flood_seen = Vec::new();
    for (id, bytes) in fed {
        if id == 1 {
            flood_seen.extend(bytes);
        } else if id == 2 {
            quiet_seen.extend(bytes);
        } else if id == 3 {
            assert_eq!(bytes, late);
        }
    }
    assert_eq!(flood_seen, flood);
    assert_eq!(quiet_seen, quiet);
    assert!(
        wake_rx.try_recv().is_ok(),
        "arrival during drain must pulse the host wake"
    );

    // Diagnostics can be noisy without being user-visible work. Hidden log
    // rows still drain in bounded chunks but must not feed damage back into
    // the host renderer.
    let logs = LogIngress::new();
    logs.push(
        (0..80)
            .map(|index| ParsedLog {
                timestamp: String::new(),
                level: LogLevel::Debug,
                original: format!("diagnostic-{index}"),
                message: format!("diagnostic-{index}"),
                worktree: None,
                target: Some("thegn::frame".to_string()),
            })
            .collect(),
    );
    let mut log_rows = Vec::new();
    let mut first_log_seq = 0;
    let mut log_total = 0;
    loop {
        let result = crate::loop_policy::drain_logs(
            &logs,
            &mut log_rows,
            &mut first_log_seq,
            crate::loop_policy::log_budget(true),
            false,
            || start,
        );
        log_total += result.applied;
        assert!(!result.dirty);
        if !result.backlog {
            break;
        }
    }
    assert_eq!(log_total, 80);
    assert_eq!(log_rows.len(), 80);

    // Idle wakes do not render; pane-only damage stays incremental; an input
    // response bypasses pane pacing and is submitted as a pane-only diff.
    let idle = decide_frame(&FrameInputs {
        have_damage: false,
        pane_only_damage: false,
        input_awaiting_frame: false,
        input_queued: false,
        writer_busy: false,
        since_last_flush: Duration::ZERO,
        window: crate::loop_policy::PANE_FRAME_WINDOW,
    });
    assert!(idle.idle_wake);
    assert!(!idle.render);

    let pane_damage = Damage {
        panes: [2].into_iter().collect(),
        ..Damage::default()
    };
    assert!(matches!(
        crate::render_plan::plan(&pane_damage, &Overlays::default()),
        RenderPlan::Incremental { panes, .. } if panes == vec![2]
    ));
    let response = decide_frame(&FrameInputs {
        have_damage: true,
        pane_only_damage: true,
        input_awaiting_frame: true,
        input_queued: false,
        writer_busy: false,
        since_last_flush: Duration::ZERO,
        window: crate::loop_policy::PANE_FRAME_WINDOW,
    });
    assert!(response.render, "an input response must bypass pane pacing");
    assert_eq!(
        crate::render_plan::plan(&pane_damage, &Overlays::default()),
        RenderPlan::Incremental {
            panes: vec![2],
            bars: false,
            statusbar: false,
            sidebar: false,
        }
    );
}
