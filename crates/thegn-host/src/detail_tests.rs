use super::*;

fn screen() -> Rect {
    Rect {
        x: 0,
        y: 0,
        cols: 120,
        rows: 40,
    }
}

#[test]
fn network_badge_says_mcps_may_still_need_network() {
    let overlay = open_detail_for(
        &BarItemId::Badge(BarBadge::Network),
        item_at(0),
        &FrameModel::default(),
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .expect("network badge has a detail view");
    let DetailContent::KeyVal(detail) = overlay.content else {
        panic!("network detail should be key/value content");
    };
    assert!(detail.pairs[0].1.contains("MCPs may still need network"));
    assert!(!detail.pairs[0].1.contains("MCPs paused"));
}

fn item_at(y: usize) -> Rect {
    Rect {
        x: 80,
        y,
        cols: 8,
        rows: 1,
    }
}

fn model_cpu(p: u8) -> FrameModel {
    FrameModel {
        stats: thegn_metrics::StatsSnapshot {
            cpu_pct: Some(p),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn cpu_maps_to_a_graph_near_the_item() {
    let model = model_cpu(42);
    let hist = TelemetryHistory::default();
    let ov = open_detail_for(
        &BarItemId::Widget("cpu".into()),
        item_at(0),
        &model,
        &StatusCtx::new_for_test(&hist),
    )
    .expect("cpu has a detail view");
    // A history graph followed by the attribution tree (THE-2025).
    let DetailContent::Sections(detail) = &ov.content else {
        panic!("cpu popup should be sectioned");
    };
    assert!(matches!(detail.sections[0], Section::Graph(_)));
    assert_eq!(ov.cols, cpu_attrib::COLS);
    // Item in the top half → drops below.
    assert!(matches!(ov.placement, Placement::NearBelow(_)));
}

#[test]
fn box_rect_encloses_the_drawn_box() {
    let model = model_cpu(42);
    let hist = TelemetryHistory::default();
    let item = item_at(0);
    let ov = open_detail_for(
        &BarItemId::Widget("cpu".into()),
        item,
        &model,
        &StatusCtx::new_for_test(&hist),
    )
    .expect("cpu has a detail view");
    let b = ov.box_rect(screen()).expect("box fits");
    // A NearBelow popup drops beneath its anchor item.
    assert!(b.y >= item.y + item.rows, "box should sit below the item");
    let contains =
        |r: Rect, x: usize, y: usize| x >= r.x && x < r.x + r.cols && y >= r.y && y < r.y + r.rows;
    // A point just inside the box is contained; a far corner is not.
    assert!(contains(b, b.x + 1, b.y + 1));
    assert!(!contains(b, 0, 0));
}

#[test]
fn absent_data_yields_no_modal() {
    let model = FrameModel::default(); // no gpu, no battery, no temp
    let hist = TelemetryHistory::default();
    for id in [
        "gpu", "battery", "temp", "load", "swap", "freq", "uptime", "pr", "tests", "loc",
    ] {
        assert!(
            open_detail_for(
                &BarItemId::Widget(id.into()),
                item_at(0),
                &model,
                &StatusCtx::new_for_test(&hist)
            )
            .is_none(),
            "{id} with no data should not open a modal"
        );
    }
}

#[test]
fn notifications_badge_is_the_unified_surface_with_a_logs_entry() {
    // The unified surface always offers at least the Logs group's quiet entry
    // point, even when nothing needs the user and the inbox is empty.
    let model = FrameModel::default();
    let ov = open_detail_for(
        &BarItemId::Badge(BarBadge::Notifications),
        item_at(39),
        &model,
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .expect("notifications always opens");
    assert_eq!(ov.title(), "Notifications");
    match ov.content {
        DetailContent::List(l) => {
            let texts: Vec<&str> = l.rows.iter().map(|r| r.text.as_str()).collect();
            assert_eq!(texts, ["Logs", "open thegn.log"]);
            assert!(l.rows[0].header, "the Logs label is a heading row");
            assert!(!l.rows[1].header, "the log entry point is selectable");
            assert!(!l.empty_hint.is_empty());
        }
        _ => panic!("expected a list"),
    }
}

#[test]
fn disk_badge_shows_free_used_total_and_worktree_rows() {
    let mut model = FrameModel::default();
    let gib = 1024u64 * 1024 * 1024;
    model.stats.disk_free_pct = Some(8);
    model.stats.disk_bytes = Some((100 * gib, 8 * gib)); // 100G total, 8G free
    let mut sizes = std::collections::HashMap::new();
    sizes.insert("/wt/a".to_string(), ((40 * gib) as i64, (30 * gib) as i64));
    model.sidebar_status = crate::sidebar::SidebarStatus {
        disk_sizes: sizes,
        ..Default::default()
    };
    let ov = open_detail_for(
        &BarItemId::Badge(BarBadge::DiskWarn),
        item_at(39),
        &model,
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .expect("disk badge opens a modal");
    assert_eq!(ov.title, "Disk space");
    match ov.content {
        DetailContent::KeyVal(kv) => {
            let keys: Vec<&str> = kv.pairs.iter().map(|(k, _, _)| k.as_str()).collect();
            assert_eq!(keys, ["free", "used", "total", "worktrees", "reclaimable"]);
            let free = &kv.pairs[0];
            assert!(free.1.contains("8%"), "free row shows %: {:?}", free.1);
            assert!(free.1.contains("8GB"), "free row shows bytes: {:?}", free.1);
            // 8% ≤ critical (10) → red.
            assert_eq!(free.2, Tok::Hue(Hue::Red));
            assert_eq!(kv.pairs[2].1, "100GB", "total bytes");
            assert_eq!(kv.pairs[3].1, "40GB", "worktree usage sum");
            assert_eq!(kv.pairs[4].1, "30GB", "reclaimable target/ sum");
        }
        _ => panic!("expected a keyval"),
    }
}

/// Regression: bytes on an SSH host were added to this machine's disk totals.
#[test]
fn disk_badge_totals_leave_out_worktrees_on_other_hosts() {
    let mut model = FrameModel::default();
    let gib = 1024i64 * 1024 * 1024;
    let status = &mut model.sidebar_status;
    status
        .disk_sizes
        .insert("/wt/near".into(), (5 * gib, 3 * gib));
    status
        .disk_sizes
        .insert("/wt/far".into(), (40 * gib, 30 * gib));
    status.disk_remote.insert("/wt/far".into());
    let ov = open_detail_for(
        &BarItemId::Badge(BarBadge::DiskWarn),
        item_at(39),
        &model,
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .expect("disk badge opens a modal");
    match ov.content {
        DetailContent::KeyVal(kv) => {
            let rows: Vec<(&str, &str)> = kv
                .pairs
                .iter()
                .map(|(k, v, _)| (k.as_str(), v.as_str()))
                .collect();
            assert_eq!(rows, [("worktrees", "5GB"), ("reclaimable", "3GB")]);
        }
        _ => panic!("expected a keyval"),
    }
}

#[test]
fn statusbar_item_opens_above_itself() {
    let model = model_cpu(10);
    let ov = open_detail_for(
        &BarItemId::Widget("cpu".into()),
        item_at(39),
        &model,
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .unwrap();
    assert!(matches!(ov.placement, Placement::NearAbove(_)));
}

#[test]
fn list_scroll_clamps_at_both_ends() {
    let rows: Vec<DetailRow> = (0..3)
        .map(|i| DetailRow::new(Tok::Slot(S::Text), "•", format!("row {i}")))
        .collect();
    let mut ov = list("L", rows, "empty", 40, 10);
    // Up at the top is a no-op.
    assert_eq!(
        ov.handle_key(&KeyCode::UpArrow, Modifiers::NONE),
        DetailOutcome::Pending
    );
    assert_eq!(ov.scroll, 0);
    // Down clamps to len-1.
    for _ in 0..10 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    }
    assert_eq!(ov.scroll, 2);
    // A plain (non-actionable) list scrolls but never fires an action.
    assert!(!ov.actionable());
}

#[test]
fn actionable_list_moves_cursor_and_fires_actions() {
    let rows: Vec<DetailRow> = (0..3)
        .map(|i| {
            DetailRow::new(Tok::Slot(S::Text), "•", format!("run {i}"))
                .on_enter(DetailAction::FocusWorktree(format!("/wt/{i}")))
                .action('o', DetailAction::OpenUrl(format!("https://ci/{i}")))
        })
        .collect();
    let mut ov = list("CI", rows, "empty", 56, 6);
    assert!(ov.actionable());
    // j moves the row cursor, not the scroll.
    assert_eq!(
        ov.handle_key(&KeyCode::Char('j'), Modifiers::NONE),
        DetailOutcome::Pending
    );
    assert_eq!(ov.sel, 1);
    assert_eq!(ov.scroll, 0);
    // Enter fires the selected row's drilldown action.
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Act(DetailAction::FocusWorktree("/wt/1".into()))
    );
    // A bound char fires that row's action; an unbound char is a no-op.
    assert_eq!(
        ov.handle_key(&KeyCode::Char('o'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::OpenUrl("https://ci/1".into()))
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Char('z'), Modifiers::NONE),
        DetailOutcome::Pending
    );
    // Esc still closes.
    assert_eq!(
        ov.handle_key(&KeyCode::Escape, Modifiers::NONE),
        DetailOutcome::Close
    );
}

#[test]
fn ci_badge_detail_is_actionable_with_a_hint() {
    let model = FrameModel {
        panel: crate::panel::PanelData {
            ci_runs: vec![thegn_core::ci::CiRun {
                id: "42".into(),
                name: "CI".into(),
                state: thegn_core::ci::CiState::Running,
                url: "https://example/42".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let ov = open_detail_for(
        &BarItemId::Badge(BarBadge::Ci),
        item_at(39),
        &model,
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .expect("ci badge opens a detail overlay");
    assert!(ov.actionable());
    assert!(ov.hint.is_some());
    assert_eq!(
        ov.action_for('t'),
        Some(DetailAction::CiTrigger {
            workflow: "CI".into()
        })
    );
    assert!(
        DetailAction::CiTrigger {
            workflow: "CI".into()
        }
        .keeps_overlay(),
        "triggering a workflow must keep its selected target visible"
    );
    // `c` cancels the running run (still on the list, before drilling).
    assert_eq!(
        ov.action_for('c'),
        Some(DetailAction::CiCancel {
            run_id: "42".into()
        })
    );
}

#[test]
fn esc_and_enter_close() {
    let mut ov = keyval(
        "k",
        vec![("a".into(), "b".into(), Tok::Slot(S::Text))],
        20,
        Placement::Center,
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Close
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Escape, Modifiers::NONE),
        DetailOutcome::Close
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Char('c'), Modifiers::CTRL),
        DetailOutcome::Close
    );
    // A graph ignores arrows (no list to scroll) but stays open.
    assert_eq!(
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE),
        DetailOutcome::Pending
    );
}

#[test]
fn renders_without_panic_and_is_legible() {
    let model = model_cpu(55);
    let mut hist = TelemetryHistory::default();
    for i in 0..50 {
        hist.push(
            &thegn_metrics::StatsSnapshot {
                cpu_pct: Some((i % 100) as u8),
                ..Default::default()
            },
            (i as u64 + 1) * 1000,
        );
    }
    let ov = open_detail_for(
        &BarItemId::Widget("cpu".into()),
        item_at(0),
        &model,
        &StatusCtx::new_for_test(&hist),
    )
    .unwrap();
    let mut s = Surface::new(120, 40);
    ov.render(&mut s, screen());
    assert!(seg::text_contrast_violations(&mut s, 3.0).is_empty());
}

fn model_loc(n: usize) -> FrameModel {
    use thegn_core::loc::{LocLang, LocReport};
    let langs = (0..n)
        .map(|i| LocLang {
            name: format!("Lang{i:02}"),
            files: i + 1,
            lines: (i + 1) * 30,
            code: (i + 1) * 20,
            comments: (i + 1) * 6,
            blanks: (i + 1) * 4,
        })
        .collect();
    FrameModel {
        loc: Some(LocReport::from_langs(langs)),
        ..Default::default()
    }
}

#[test]
fn loc_opens_a_scrollable_tokei_table() {
    let model = model_loc(20);
    let mut ov = open_detail_for(
        &BarItemId::Widget("loc".into()),
        item_at(39),
        &model,
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .expect("loc opens a detail overlay");
    // A table (not a keyval), with the Total footer and the full header set.
    let (headers, len) = match &ov.content {
        DetailContent::Table(t) => {
            assert_eq!(t.total[0], "Total");
            assert_eq!(t.headers.len(), 6);
            assert_eq!(t.headers[0], "Language");
            (t.headers.clone(), t.rows.len())
        }
        _ => panic!("expected a table"),
    };
    assert_eq!(len, 20);
    assert_eq!(headers[3], "Code");
    // Non-actionable: j/k scroll and clamp at the last row; Enter closes.
    assert!(!ov.actionable());
    for _ in 0..50 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    }
    assert_eq!(ov.scroll, len - 1);
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Close
    );
}

#[test]
fn loc_table_renders_legibly() {
    let model = model_loc(8);
    let ov = open_detail_for(
        &BarItemId::Widget("loc".into()),
        item_at(39),
        &model,
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .unwrap();
    let mut s = Surface::new(120, 40);
    ov.render(&mut s, screen());
    assert!(seg::text_contrast_violations(&mut s, 3.0).is_empty());
}

// --- notifications + log viewer ---------------------------------------

use thegn_core::notification::{Notification, NotificationKind};

fn notif(kind: NotificationKind, source_ref: &str, msg: &str, age_secs: i64) -> Notification {
    Notification {
        id: 1,
        kind,
        source_ref: source_ref.into(),
        message: msg.into(),
        created_at_ms: thegn_core::util::now() - age_secs,
        read: false,
        worktree_path: String::new(),
    }
}

fn err_line(msg: &str) -> LogLine {
    LogLine {
        timestamp: "2026-06-05T12:00:00".into(),
        level: LogLevel::Error,
        target: "thegn".into(),
        message: msg.into(),
        raw: format!("2026-06-05T12:00:00  ERROR thegn  {msg}"),
    }
}

fn info_line(msg: &str) -> LogLine {
    LogLine {
        timestamp: "2026-06-05T12:00:01".into(),
        level: LogLevel::Info,
        target: "thegn".into(),
        message: msg.into(),
        raw: format!("2026-06-05T12:00:01  INFO  thegn  {msg}"),
    }
}

fn notif_model(notifications: Vec<Notification>, log_tail: Vec<LogLine>) -> FrameModel {
    FrameModel {
        panel: crate::panel::PanelData {
            notifications,
            log_tail,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn open_notifications(model: &FrameModel) -> DetailOverlay {
    open_detail_for(
        &BarItemId::Badge(BarBadge::Notifications),
        item_at(39),
        model,
        &StatusCtx::new_for_test(&TelemetryHistory::default()),
    )
    .expect("notifications always opens")
}

#[test]
fn notification_note_is_a_real_age_not_a_millisecond_bug() {
    // Regression: `created_at_ms` is epoch *seconds*, so the note must go
    // through `util::age` — a 3-minute-old entry reads "3m ago", never the
    // "20617d" a ms-vs-s mixup produced.
    let model = notif_model(
        vec![notif(NotificationKind::WorktreeCreated, "wt", "ready", 180)],
        vec![],
    );
    let ov = open_notifications(&model);
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    // The row lives under the "Notifications" group heading now — find it by text.
    let row = l
        .rows
        .iter()
        .find(|r| !r.header && r.text == "ready")
        .expect("the notification row");
    let note = row.note.as_deref().unwrap();
    assert!(note.ends_with("ago"), "note: {note}");
    assert!(!note.contains("20617"), "note: {note}");
    assert!(note.starts_with('3'), "note: {note}");
}

#[test]
fn notifications_are_actionable_with_dismiss_clear_keys() {
    let model = notif_model(
        vec![notif(NotificationKind::WorktreeCreated, "wt", "ready", 5)],
        vec![],
    );
    let mut ov = open_notifications(&model);
    assert!(ov.actionable());
    assert!(ov.hint.is_some());
    assert_eq!(
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::DismissNotification { id: 1 })
    );
    // The one clear-all key across every surface is `a` (the `X`/`R` aliases
    // were retired) — and from a notification row it is the same total clear
    // (acks the live needs-you set too), not a notifications-only sweep.
    assert_eq!(
        ov.handle_key(&KeyCode::Char('a'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::AckAllAttention)
    );
}

#[test]
fn suggest_ci_notification_exposes_the_same_candidate_action() {
    let model = notif_model(
        vec![Notification {
            id: 9,
            kind: NotificationKind::PrQueueNeedsHuman,
            source_ref: "ci-autofix:/wt/repo:run-7:job-3:abc123".into(),
            message:
                "CI job build failed for PR #4; CI log evidence is ready for a PR-agent handoff"
                    .into(),
            created_at_ms: thegn_core::util::now() - 5,
            read: false,
            worktree_path: "/wt/repo".into(),
        }],
        vec![],
    );
    let mut ov = open_notifications(&model);
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    assert!(l.rows.iter().any(|row| {
        row.actions.iter().any(|(key, action)| {
            *key == 'f'
                && *action
                    == DetailAction::CiAutofix {
                        candidate: thegn_core::ci_log::CiLogCandidate {
                            worktree: "/wt/repo".into(),
                            run_id: "run-7".into(),
                            job_id: "job-3".into(),
                            head_sha: "abc123".into(),
                            context: String::new(),
                            attempt: None,
                        },
                    }
        })
    }));
    assert_eq!(
        ov.handle_key(&KeyCode::Char('f'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::CiAutofix {
            candidate: thegn_core::ci_log::CiLogCandidate {
                worktree: "/wt/repo".into(),
                run_id: "run-7".into(),
                job_id: "job-3".into(),
                head_sha: "abc123".into(),
                context: String::new(),
                attempt: None,
            },
        })
    );
}

/// Read rows are history, not "needs you": they belong to the panel's inbox
/// section (show-read toggle), never this surface. Listing them dimmed was
/// what made `x`/`a` look inert — nothing ever left the list.
#[test]
fn unified_surface_lists_only_unread_rows() {
    let mut read = notif(NotificationKind::Mentioned, "pr:1", "seen", 5);
    read.id = 2;
    read.read = true;
    let model = notif_model(
        vec![notif(NotificationKind::Mentioned, "pr:2", "fresh", 5), read],
        vec![],
    );
    let ov = open_notifications(&model);
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    let texts: Vec<&str> = l.rows.iter().map(|r| r.text.as_str()).collect();
    assert!(texts.contains(&"fresh"), "{texts:?}");
    assert!(
        !texts.contains(&"seen"),
        "read rows must not show: {texts:?}"
    );
}

/// Inbox rows are grouped by kind: a finished agent lands under "Finished",
/// an alert-priority failure under "Failed", the rest under "Info".
#[test]
fn unified_surface_groups_by_kind() {
    let model = notif_model(
        vec![
            notif(NotificationKind::AgentDone, "wt", "finished", 5),
            notif(NotificationKind::AgentFailed, "wt2", "failed", 6),
            notif(NotificationKind::Mentioned, "pr:1", "mentioned", 7),
        ],
        vec![],
    );
    let ov = open_notifications(&model);
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    let under = |text: &str| -> String {
        let i = l.rows.iter().position(|r| r.text == text).unwrap();
        l.rows[..i]
            .iter()
            .rev()
            .find(|r| r.header)
            .map(|r| r.text.clone())
            .unwrap()
    };
    assert_eq!(under("finished"), "Finished (1)");
    assert_eq!(under("failed"), "Failed (1)");
    assert_eq!(under("mentioned"), "Info (1)");
    assert_eq!(l.rows[0].text, "1 failed \u{b7} 1 finished \u{b7} 1 info");
}

/// Navigating must never acknowledge: moving the cursor over an unread row
/// used to mark it read (so `x` had nothing left to do). Only `x` acts, and
/// the row then leaves the list in place, taking an emptied header with it.
#[test]
fn navigation_never_acks_and_x_removes_the_row_in_place() {
    let mut a = notif(NotificationKind::Mentioned, "pr:1", "one", 5);
    a.id = 1;
    let mut b = notif(NotificationKind::Mentioned, "pr:2", "two", 6);
    b.id = 2;
    let model = notif_model(vec![a, b], vec![]);
    let mut ov = open_notifications(&model);
    assert_eq!(
        ov.handle_key(&KeyCode::Char('j'), Modifiers::NONE),
        DetailOutcome::Pending
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Char('k'), Modifiers::NONE),
        DetailOutcome::Pending
    );
    // `x` on the first row → dismiss id 1, and the overlay stays open.
    let out = ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE);
    assert_eq!(
        out,
        DetailOutcome::Act(DetailAction::DismissNotification { id: 1 })
    );
    assert!(DetailAction::DismissNotification { id: 1 }.keeps_overlay());
    ov.remove_selected();
    let texts = |ov: &DetailOverlay| -> Vec<String> {
        let DetailContent::List(l) = &ov.content else {
            panic!("expected a list");
        };
        l.rows.iter().map(|r| r.text.clone()).collect()
    };
    let t = texts(&ov);
    assert!(!t.contains(&"one".to_string()), "{t:?}");
    assert!(t.contains(&"two".to_string()), "{t:?}");
    // The cursor landed on the next row, so `x` now dismisses id 2 …
    assert_eq!(
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::DismissNotification { id: 2 })
    );
    ov.remove_selected();
    // … and the emptied "Notifications" header went with it; Logs remains.
    assert_eq!(
        texts(&ov),
        vec!["Logs".to_string(), "open thegn.log".into()]
    );
    assert!(ov.actionable());
}

/// The surface is sized to the terminal: it grows with the screen instead of
/// truncating every message into a fixed 62×18 box, and never exceeds what
/// the layer will draw.
#[test]
fn unified_surface_is_sized_to_the_screen() {
    let long = "x".repeat(120);
    let model = notif_model(
        (0..30)
            .map(|i| {
                let mut n = notif(NotificationKind::Mentioned, "pr", &long, 5);
                n.id = i + 1;
                n
            })
            .collect(),
        vec![],
    );
    let hist = TelemetryHistory::default();
    let open_on = |cols, rows| {
        let screen = Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        };
        open_detail_for(
            &BarItemId::Badge(BarBadge::Notifications),
            item_at(39),
            &model,
            &StatusCtx::new_for_test_on(&hist, screen),
        )
        .expect("opens")
    };
    let big = open_on(200, 50);
    assert!(
        big.cols > 62 && big.cols <= 200 * 3 / 4,
        "cols {}",
        big.cols
    );
    assert!(big.rows > 18 && big.rows <= 47, "rows {}", big.rows);
    let small = open_on(80, 24);
    assert_eq!(
        small.cols, 62,
        "¾ of 80 is under the floor: the floor holds"
    );
    assert_eq!(small.rows, 21, "clamped to screen − 3");
    let tiny = open_on(60, 24);
    assert_eq!(tiny.cols, 54, "clamped to screen − 6");
    // The floor holds on an empty inbox (just the Logs entry).
    let empty = open_detail_for(
        &BarItemId::Badge(BarBadge::Notifications),
        item_at(39),
        &FrameModel::default(),
        &StatusCtx::new_for_test_on(
            &hist,
            Rect {
                x: 0,
                y: 0,
                cols: 200,
                rows: 50,
            },
        ),
    )
    .expect("opens");
    assert_eq!(empty.cols, 62);
    assert_eq!(empty.rows, 8);
}

#[test]
fn log_error_notification_drills_into_the_log_view_in_place() {
    let model = notif_model(
        vec![notif(
            NotificationKind::LogError,
            "log:thegn",
            "1 error in thegn.log",
            5,
        )],
        vec![info_line("started"), err_line("boom"), info_line("more")],
    );
    let mut ov = open_notifications(&model);
    // `o` on the log row opens the full-log pager.
    assert_eq!(
        ov.handle_key(&KeyCode::Char('o'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::OpenLogPager)
    );
    // Enter drills in place: content becomes the (error-gated) log view.
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Pending
    );
    let DetailContent::Log(l) = &ov.content else {
        panic!("expected the log view");
    };
    assert_eq!(l.level, Some(LogLevel::Error));
    assert_eq!(l.matches().len(), 1, "only the ERROR line matches");
    // `l` widens the gate to warn+, which now also admits the INFO lines…
    ov.handle_key(&KeyCode::Char('l'), Modifiers::NONE);
    // …cycle all the way to "all" and every line is visible.
    for _ in 0..4 {
        ov.handle_key(&KeyCode::Char('l'), Modifiers::NONE);
    }
    let DetailContent::Log(l) = &ov.content else {
        panic!("expected the log view");
    };
    assert_eq!(l.level, None, "cycled to all levels");
    assert_eq!(l.matches().len(), 3);
    // `F` opens the full log; Enter copies the selected line; Esc closes.
    assert_eq!(
        ov.handle_key(&KeyCode::Char('F'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::OpenLogPager)
    );
    assert!(matches!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Act(DetailAction::CopyLine(_))
    ));
    assert_eq!(
        ov.handle_key(&KeyCode::Escape, Modifiers::NONE),
        DetailOutcome::Close
    );
}

#[test]
fn log_drilldown_shows_error_that_scrolled_past_the_plain_tail() {
    // Regression: the notification counts errors over the whole file, but the
    // drilldown payload used to be the last 400 lines of *all* levels. A single
    // ERROR older than that window left the error-gated view empty ("no matching
    // log lines"). `error_inclusive_tail` folds the recent errors back in.
    let mut all_lines = vec![err_line("boom")]; // the counted error, at the very start
    all_lines.extend((0..1000).map(|i| info_line(&format!("noise {i}"))));
    let log_tail = thegn_core::log_view::error_inclusive_tail(&all_lines, 400, 200);
    let model = notif_model(
        vec![notif(
            NotificationKind::LogError,
            "log:thegn",
            "1 error in thegn.log",
            5,
        )],
        log_tail,
    );
    let mut ov = open_notifications(&model);
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Pending
    );
    let DetailContent::Log(l) = &ov.content else {
        panic!("expected the log view");
    };
    assert_eq!(l.level, Some(LogLevel::Error));
    assert!(
        !l.matches().is_empty(),
        "the scrolled-out ERROR must still appear in the drilldown"
    );
}

#[test]
fn log_view_text_filter_narrows_and_reclamps() {
    let model = notif_model(
        vec![notif(NotificationKind::LogError, "log:thegn", "errs", 5)],
        vec![err_line("connection refused"), err_line("disk full")],
    );
    let mut ov = open_notifications(&model);
    ov.handle_key(&KeyCode::Enter, Modifiers::NONE);
    // `/` enters filter-edit; typing narrows the view; letters don't close.
    ov.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
    for c in "disk".chars() {
        assert_eq!(
            ov.handle_key(&KeyCode::Char(c), Modifiers::NONE),
            DetailOutcome::Pending
        );
    }
    let DetailContent::Log(l) = &ov.content else {
        panic!("expected the log view");
    };
    assert!(l.filter_edit);
    assert_eq!(l.matches().len(), 1);
    // Enter leaves edit mode (does not copy while editing).
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Pending
    );
    assert!(matches!(&ov.content, DetailContent::Log(l) if !l.filter_edit));
}

#[test]
fn log_view_renders_legibly() {
    let model = notif_model(
        vec![notif(NotificationKind::LogError, "log:thegn", "errs", 5)],
        vec![err_line("boom"), info_line("ok"), err_line("kaboom")],
    );
    let mut ov = open_notifications(&model);
    ov.handle_key(&KeyCode::Enter, Modifiers::NONE);
    let mut s = Surface::new(120, 40);
    ov.render(&mut s, screen());
    assert!(seg::text_contrast_violations(&mut s, 3.0).is_empty());
}

#[test]
fn notification_rows_replace_terminal_and_format_controls() {
    let model = notif_model(
        vec![notif(
            NotificationKind::AgentFailed,
            "THE-1\r\n",
            "x\r\ny\u{202e}",
            5,
        )],
        vec![],
    );
    let ov = open_notifications(&model);
    let DetailContent::List(list) = &ov.content else {
        panic!("expected notification list");
    };
    let text = list
        .rows
        .iter()
        .map(|row| row.text.as_str())
        .collect::<String>();

    for ch in ['\r', '\n', '\u{202e}'] {
        assert!(!text.contains(ch), "rendered notification contains {ch:?}");
    }
    assert!(text.contains('\u{fffd}'));
}

#[test]
fn log_view_replaces_carriage_return_and_line_separator() {
    let model = notif_model(
        vec![notif(NotificationKind::LogError, "log:thegn", "errs", 5)],
        vec![err_line("a\rb\u{2028}")],
    );
    let mut ov = open_notifications(&model);
    ov.handle_key(&KeyCode::Enter, Modifiers::NONE);
    let mut s = Surface::new(120, 40);
    ov.render(&mut s, screen());
    let text = s
        .screen_cells()
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.str().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("a\u{fffd}b\u{fffd}"), "screen was: {text:?}");
}

// --- unified surface: grouping, dedup, cursor-skip, log gate -----------

/// Attach a needs-you (Failure-tier) attention signal for `path` to `model`.
fn needs_you(model: &mut FrameModel, path: &str) {
    use thegn_core::attention::{AttentionReason, AttentionScore, AttentionTier};
    model.sidebar_status.attention.insert(
        path.into(),
        AttentionScore {
            tier: AttentionTier::Failure,
            sub: 2,
            reason: AttentionReason::ProcessFailed,
            since: Some(thegn_core::util::now() - 60),
            episode: 0,
        },
    );
}

#[test]
fn needs_you_enter_activates_a_dormant_pipeline_worktree_target() {
    let path = "/wt/pipeline";
    let mut model = FrameModel::default();
    needs_you(&mut model, path);
    let target = crate::sidebar::RowTarget::Workspace {
        repo_path: "/repo".into(),
        group: Some("feat/pipeline".into()),
    };
    model.sidebar_rows.push(crate::sidebar::SidebarRow {
        folder_gone: false,
        worktree_path: Some(path.into()),
        tab_target: Some(target.clone()),
        ..crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::PipelineWorktree,
            3,
            "feat/pipeline",
            "repo",
        )
    });

    let ov = open_notifications(&model);
    let DetailContent::List(list) = &ov.content else {
        panic!("expected a list");
    };
    let row = list
        .rows
        .iter()
        .find(|row| row.text.contains("process failed"))
        .unwrap();
    assert_eq!(row.enter, Some(DetailAction::ActivateTarget(target)));
}

#[test]
fn unified_surface_groups_by_section_and_dedups_worktree_alerts() {
    // A per-worktree failure that already shows under "Needs you" must NOT be
    // repeated in "Alerts"; a host-global alert (no worktree) still shows there.
    let mut model = notif_model(
        vec![
            Notification {
                worktree_path: "/wt/a".into(),
                ..notif(NotificationKind::ProcessFailed, "proc", "a failed", 60)
            },
            notif(NotificationKind::AgentFailed, "agent", "global boom", 120),
            notif(
                NotificationKind::Assigned,
                "linear:1",
                "assigned to you",
                200,
            ),
        ],
        vec![],
    );
    needs_you(&mut model, "/wt/a");
    let ov = open_notifications(&model);
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    let headers: Vec<&str> = l
        .rows
        .iter()
        .filter(|r| r.header)
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(
        headers,
        ["2 failed \u{b7} 1 info", "Failed (2)", "Info (1)", "Logs"]
    );
    let body: Vec<&str> = l
        .rows
        .iter()
        .filter(|r| !r.header)
        .map(|r| r.text.as_str())
        .collect();
    // /wt/a surfaces once — the Needs-you rollup row — and its raw alert is gone.
    assert!(
        body.iter().any(|t| t.contains("process failed")),
        "needs-you row present: {body:?}"
    );
    assert!(
        !body.contains(&"a failed"),
        "worktree alert deduped: {body:?}"
    );
    // The host-global alert and the notice history both survive.
    assert!(
        body.contains(&"global boom"),
        "global alert in Alerts: {body:?}"
    );
    assert!(
        body.contains(&"assigned to you"),
        "notice history: {body:?}"
    );
    assert!(body.contains(&"open thegn.log"), "logs entry: {body:?}");
}

#[test]
fn needs_you_rows_group_other_repos_separately() {
    // Two needs-you worktrees, only one in the active repo's scope. The
    // out-of-scope one must NOT be silently swallowed — it moves to its own
    // "Other repos" group, still selectable and still ackable.
    let mut model = notif_model(vec![], vec![]);
    needs_you(&mut model, "/wt/mine");
    needs_you(&mut model, "/wt/theirs");
    model.sidebar_status.repo_scope = Some(["/wt/mine".to_string()].into_iter().collect());

    let headers = |m: &FrameModel| {
        let ov = open_notifications(m);
        let DetailContent::List(l) = &ov.content else {
            panic!("expected a list");
        };
        l.rows
            .iter()
            .filter(|r| r.header)
            .map(|r| r.text.clone())
            .collect::<Vec<_>>()
    };
    let h = headers(&model);
    assert_eq!(
        h,
        ["1 failed", "Failed (1)", "Other repos (1)", "Logs"],
        "{h:?}"
    );

    // Each group holds exactly one row, and the out-of-scope one keeps its `x`
    // ack action — scoping quiets the nag, it doesn't remove the affordance.
    let ov = open_notifications(&model);
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    let body: Vec<&crate::detail::DetailRow> = l.rows.iter().filter(|r| !r.header).collect();
    assert_eq!(body.len(), 3, "one per group plus the logs entry");
    assert!(
        body.iter()
            .filter(|r| r.text.contains("process failed"))
            .all(|r| r.actions.iter().any(|(k, _)| *k == 'x')),
        "both needs-you rows keep the dismiss key"
    );

    // Widened (`repo_scope: None`, what the `g` toggle hydrates): one group.
    model.sidebar_status.repo_scope = None;
    let h = headers(&model);
    assert_eq!(h, ["2 failed", "Failed (2)", "Logs"], "{h:?}");
}

#[test]
fn cursor_skips_group_headers() {
    // Walk the whole surface: the row cursor is never allowed to rest on a dim
    // group heading.
    let mut model = notif_model(
        vec![
            notif(NotificationKind::AgentFailed, "agent", "boom", 10),
            notif(NotificationKind::Assigned, "linear:1", "assigned", 20),
        ],
        vec![],
    );
    needs_you(&mut model, "/wt/a");
    let mut ov = open_notifications(&model);
    let on_header = |ov: &DetailOverlay| {
        let DetailContent::List(l) = &ov.content else {
            panic!("expected a list");
        };
        l.rows[ov.sel].header
    };
    assert!(!on_header(&ov), "opens on a selectable row, not a header");
    for _ in 0..8 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
        assert!(!on_header(&ov), "cursor landed on a header");
    }
    for _ in 0..8 {
        ov.handle_key(&KeyCode::UpArrow, Modifiers::NONE);
        assert!(!on_header(&ov), "cursor landed on a header");
    }
}

#[test]
fn logs_group_is_a_single_quiet_entry_folding_dev_log_errors() {
    // In dev mode a `log:thegn` notification exists; it folds into the one Logs
    // entry (labelled by its message) and never becomes a red Alerts row — so a
    // flapping log can't stack duplicate rows.
    let model = notif_model(
        vec![notif(
            NotificationKind::LogError,
            "log:thegn",
            "2 errors in thegn.log",
            30,
        )],
        vec![err_line("boom")],
    );
    let ov = open_notifications(&model);
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    let headers: Vec<&str> = l
        .rows
        .iter()
        .filter(|r| r.header)
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(
        headers,
        ["Logs"],
        "a lone log error is Logs-only, never Alerts"
    );
    let log_rows: Vec<&str> = l
        .rows
        .iter()
        .filter(|r| matches!(r.enter, Some(DetailAction::ShowLog(_))))
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(log_rows, ["2 errors in thegn.log"]);
}

/// A model with disk + network + gpu + battery populated, for the sectioned
/// widget popups.
fn model_full() -> FrameModel {
    FrameModel {
        stats: thegn_metrics::StatsSnapshot {
            mem_gib: Some((6.0, 16.0)),
            swap_gib: Some((0.5, 8.0)),
            gpu_pct: Some(40),
            gpu_mem_mib: Some((2048, 8192)),
            gpu_temp_c: Some(55.0),
            gpu_power_w: Some(60.0),
            net_bps: Some((1024, 2048)),
            net_ifaces: vec![
                thegn_metrics::NetIface {
                    name: "eth0".into(),
                    rx_bps: 1024,
                    tx_bps: 2048,
                    kind: thegn_metrics::IfaceKind::Ethernet,
                    up: Some(true),
                    physical: true,
                },
                thegn_metrics::NetIface {
                    name: "wlan0".into(),
                    rx_bps: 512,
                    tx_bps: 256,
                    kind: thegn_metrics::IfaceKind::Wifi,
                    up: Some(true),
                    physical: true,
                },
            ],
            battery: Some((72, false)),
            battery_power_w: Some(12.5),
            disks: vec![
                thegn_metrics::DiskInfo {
                    name: "nvme0n1p2".into(),
                    mount: "/".into(),
                    free_pct: 42,
                    read_bps: 1_500_000,
                    write_bps: 200_000,
                    kind: thegn_metrics::DiskKind::Ssd,
                    extra_mounts: 0,
                },
                thegn_metrics::DiskInfo {
                    name: "sda1".into(),
                    mount: "/mnt/data".into(),
                    free_pct: 8,
                    read_bps: 0,
                    write_bps: 0,
                    kind: thegn_metrics::DiskKind::Hdd,
                    extra_mounts: 0,
                },
            ]
            .into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn rich_widgets_map_to_sections() {
    let model = model_full();
    let hist = TelemetryHistory::default();
    for w in ["disk", "mem", "net", "gpu", "battery"] {
        let ov = open_detail_for(
            &BarItemId::Widget(w.into()),
            item_at(0),
            &model,
            &StatusCtx::new_for_test(&hist),
        )
        .unwrap_or_else(|| panic!("{w} should open a detail"));
        assert!(
            matches!(ov.content, DetailContent::Sections(_)),
            "{w} should be a sectioned popup"
        );
    }
}

#[test]
fn section_height_sums_its_rows() {
    assert_eq!(
        Section::Heading {
            label: "h".into(),
            note: None
        }
        .height(),
        1
    );
    assert_eq!(
        Section::Sparkrow {
            label: "s".into(),
            spark: vec![0.1, 0.2],
            cur: "x".into(),
            tone: Tok::Slot(S::Text),
        }
        .height(),
        1
    );
    let g = |height, footer: Option<&str>| {
        Section::Graph(GraphSection {
            label: "g".into(),
            cur: "c".into(),
            footer: footer.map(str::to_string),
            series: vec![],
            tone: Tok::Slot(S::Text),
            height,
            series2: None,
            ..Default::default()
        })
    };
    assert_eq!(g(5, Some("f")).height(), 7); // header + 5 + footer
    assert_eq!(g(5, None).height(), 6); // header + 5
    assert_eq!(Section::KeyVal(vec![]).height(), 0);
    let tbl = |header: Vec<String>, n: usize| {
        Section::Table(TableSection {
            header,
            rows: (0..n)
                .map(|_| vec![Cell::Text("x".into(), Tok::Slot(S::Text))])
                .collect(),
            sel: None,
        })
    };
    assert_eq!(tbl(vec!["h".into()], 2).height(), 3); // header + 2
    assert_eq!(tbl(vec![], 2).height(), 2); // no header
}

#[test]
fn battery_eta_projects_from_slope() {
    // Discharging on battery → a projected time (leading zeros ignored).
    assert!(
        battery_eta(&[0.0, 0.0, 0.9, 0.8, 0.7, 0.6], false)
            .unwrap()
            .starts_with('~')
    );
    // Charging on AC → time-to-full.
    assert!(battery_eta(&[0.4, 0.5, 0.6, 0.7], true).is_some());
    // Flat charge → no projection.
    assert_eq!(battery_eta(&[0.5, 0.5, 0.5], false), None);
    // Slope contradicts the source (falling while "on AC") → no guess.
    assert_eq!(battery_eta(&[0.9, 0.8, 0.7], true), None);
    // Too little history → None.
    assert_eq!(battery_eta(&[0.8], false), None);
}

#[test]
fn sections_popup_renders_legibly() {
    let model = model_full();
    let mut hist = TelemetryHistory::default();
    for i in 0..60u64 {
        hist.push(&model.stats, (i + 1) * 1000);
    }
    for w in ["disk", "net", "gpu", "battery", "mem"] {
        let ov = open_detail_for(
            &BarItemId::Widget(w.into()),
            item_at(0),
            &model,
            &StatusCtx::new_for_test(&hist),
        )
        .unwrap();
        let mut s = Surface::new(120, 40);
        ov.render(&mut s, screen());
        assert!(
            seg::text_contrast_violations(&mut s, 3.0).is_empty(),
            "{w} popup has an unreadable cell"
        );
    }
}

#[test]
fn daemon_chip_opens_expanded_status_modal() {
    use crate::chrome::{DaemonChipState, DaemonStatus};
    let model = FrameModel {
        daemon_state: DaemonChipState::Persist,
        ..Default::default()
    };
    // A present daemon so the identity section renders pid/version/uptime.
    let daemon = DaemonStatus {
        present: true,
        pid: Some(4242),
        version: "9.9.9".into(),
        hostname: "box".into(),
        started_at_ms: 0,
        heartbeat_at: 60_000,
        ..Default::default()
    };
    let hist = TelemetryHistory::default();
    let sessions = crate::detail::DaemonSessions::default();
    let dcfg = thegn_core::config::DaemonConfig::default();
    let ctx = StatusCtx {
        hist: &hist,
        loop_perf: &crate::telemetry::LoopPerfHistory::default(),
        daemon: &daemon,
        sessions: &sessions,
        sessions_age_secs: None,
        daemon_cfg: &dcfg,
        cal: &crate::calendar_docs::CalendarDocs::default(),
        screen: screen(),
        now_ms: 60_000, // 60s of daemon uptime
        uptime_secs: 125,
    };
    let ov = open_detail_for(
        &BarItemId::Badge(BarBadge::Persist),
        item_at(39), // bottom half → floats upward
        &model,
        &ctx,
    )
    .expect("daemon chip has a detail view");
    assert_eq!(ov.title(), "thegn status");
    assert!(matches!(ov.content, DetailContent::Sections(_)));
    // Anchored upward from a bottom-bar item.
    assert!(matches!(ov.placement, Placement::NearAbove(_)));
    // It renders without a contrast violation (readable on the theme).
    let mut s = Surface::new(120, 40);
    ov.render(&mut s, screen());
    assert!(seg::text_contrast_violations(&mut s, 3.0).is_empty());
}

/// Build a status modal against `screen`, with the given daemon session state.
#[cfg(test)]
fn status_modal_on(
    sessions: &crate::detail::DaemonSessions,
    screen_rect: Rect,
) -> crate::detail::DetailOverlay {
    use crate::chrome::{DaemonChipState, DaemonStatus};
    let model = FrameModel {
        daemon_state: DaemonChipState::Persist,
        daemon_panes: 2,
        pane_count: 3,
        ..Default::default()
    };
    let daemon = DaemonStatus {
        present: true,
        pid: Some(4242),
        version: "9.9.9".into(),
        hostname: "box".into(),
        endpoint: "/run/user/1000/thegn/daemon.sock".into(),
        scope: "/home/u/.local/state/thegn".into(),
        daemon_id: "9f3c2a11deadbeef".into(),
        started_at_ms: 0,
        heartbeat_at: 60_000,
        ..Default::default()
    };
    let hist = TelemetryHistory::default();
    let dcfg = thegn_core::config::DaemonConfig::default();
    let ctx = StatusCtx {
        hist: &hist,
        loop_perf: &crate::telemetry::LoopPerfHistory::default(),
        daemon: &daemon,
        sessions,
        sessions_age_secs: None,
        daemon_cfg: &dcfg,
        cal: &crate::calendar_docs::CalendarDocs::default(),
        screen: screen_rect,
        now_ms: 60_000,
        uptime_secs: 125,
    };
    open_detail_for(
        &BarItemId::Badge(BarBadge::Persist),
        item_at(screen_rect.rows.saturating_sub(1)),
        &model,
        &ctx,
    )
    .expect("daemon chip has a detail view")
}

/// One daemon session, as `/v1/sessions` would report it.
#[cfg(test)]
fn session_info(id: &str, program: &str, attached: u32) -> thegn_svc::control::SessionInfo {
    thegn_svc::control::SessionInfo {
        id: id.into(),
        worktree: Some("/repo/app/feature-x".into()),
        program: program.into(),
        cwd: None,
        rows: 40,
        cols: 120,
        created_at_ms: 0,
        attached_clients: attached,
        lease_expires_at: None,
        pid: Some(77),
        ..Default::default()
    }
}

/// Render an overlay and flatten it to text, for content assertions.
#[cfg(test)]
fn rendered_text(ov: &crate::detail::DetailOverlay, screen_rect: Rect) -> String {
    let mut s = Surface::new(screen_rect.cols, screen_rect.rows);
    ov.render(&mut s, screen_rect);
    s.screen_chars_to_string()
}

/// The regression guard for the reported bug: a daemon serving live sessions
/// must NOT render a zero count. The old modal derived counts from the lease
/// table, which records only detached sessions, so this read `0 (0 attached)`
/// while panes were being served.
#[test]
fn status_modal_reports_live_sessions_not_zero() {
    let sessions = crate::detail::DaemonSessions::Live(vec![
        session_info("9f3c2a11", "nvim", 1),
        session_info("2b7ec140", "zsh", 1),
        session_info("4410ffa2", "cargo", 0),
    ]);
    let sc = Rect::full(120, 40);
    let text = rendered_text(&status_modal_on(&sessions, sc), sc);
    assert!(text.contains("3 live"), "session count missing:\n{text}");
    assert!(
        text.contains("2 attached"),
        "attached count missing:\n{text}"
    );
    assert!(text.contains("1 warm"), "warm count missing:\n{text}");
    // The table itself renders, not just the summary.
    assert!(text.contains("9f3c2a11"), "session id missing:\n{text}");
    assert!(text.contains("nvim"), "program missing:\n{text}");
    // And never the old, always-wrong rendering.
    assert!(
        !text.contains("0 (0 attached)"),
        "stale zero count:\n{text}"
    );
}

/// "Never asked" and "asked, none" must not render the same.
#[test]
fn status_modal_distinguishes_probe_states() {
    use crate::detail::DaemonSessions;
    let sc = Rect::full(120, 40);
    for (state, want) in [
        (DaemonSessions::Unknown, "unavailable"),
        (DaemonSessions::Live(vec![]), "none"),
    ] {
        let text = rendered_text(&status_modal_on(&state, sc), sc);
        assert!(
            text.contains(want),
            "{state:?} should say {want:?}:\n{text}"
        );
    }
}

/// Bug A guard: a stack taller than the screen must clamp its box AND stay
/// reachable by the scroll keys. `sections()` used to set `rows` to the full
/// content height, which made `scroll_max()` zero — the overflow was clipped by
/// the layer and unreachable.
#[test]
fn status_modal_scrolls_when_taller_than_screen() {
    let sessions = crate::detail::DaemonSessions::Live(
        (0..6)
            .map(|i| session_info(&format!("s{i}"), "zsh", 1))
            .collect(),
    );
    let sc = Rect::full(120, 24);
    let mut ov = status_modal_on(&sessions, sc);
    assert!(ov.rows < ov.content_rows(), "expected an overflowing stack");
    assert_eq!(
        ov.rows,
        sc.rows - 3,
        "box must clamp to the drawable height"
    );
    assert!(ov.scroll_max() > 0, "overflow must be reachable");
    for _ in 0..100 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    }
    assert_eq!(ov.scroll, ov.content_rows() - ov.rows);
}

/// Bug B guard: `viz::braille_graph` truncates to the first `w*2` samples rather
/// than resampling, and the series are right-aligned with "now" at the right —
/// so a sample count derived from the *requested* width would silently drop the
/// newest samples on any narrower terminal.
#[test]
fn status_modal_series_length_matches_the_clamped_width() {
    let sessions = crate::detail::DaemonSessions::default();
    let sc = Rect::full(74, 40); // clamps content to 74 - 6 = 68 cells
    let ov = status_modal_on(&sessions, sc);
    assert_eq!(ov.cols, 68, "content width must clamp to the screen");
    let DetailContent::Sections(d) = &ov.content else {
        panic!("expected a sections popup");
    };
    let graph = d
        .sections
        .iter()
        .find_map(|s| match s {
            Section::Graph(g) if g.label == "MEMORY" => Some(g),
            _ => None,
        })
        .expect("the memory graph");
    assert_eq!(graph.series.len(), 68 * 2);
}

/// Readable on the theme at both the wide (2-column grid) and narrow
/// (single-column) layouts.
#[test]
fn status_modal_is_readable_at_every_width() {
    let sessions = crate::detail::DaemonSessions::Live(vec![session_info("a1", "zsh", 1)]);
    for cols in [120, 94, 74, 60] {
        let sc = Rect::full(cols, 40);
        let ov = status_modal_on(&sessions, sc);
        let mut s = Surface::new(cols, 40);
        ov.render(&mut s, sc);
        assert!(
            seg::text_contrast_violations(&mut s, 3.0).is_empty(),
            "contrast violation at {cols} cols"
        );
    }
}

/// `refresh_open` is title-guarded: it must leave any other overlay alone.
#[test]
fn refresh_open_only_touches_the_status_modal() {
    let hist = TelemetryHistory::default();
    let model = FrameModel::default();
    let ctx = StatusCtx::new_for_test(&hist);
    // No overlay at all.
    let mut slot = None;
    assert!(!crate::detail::status_modal::refresh_open(
        &mut slot, &model, &ctx
    ));
    // A different overlay stays untouched.
    let mut slot = Some(crate::detail::usage_loading(60, 10));
    assert!(!crate::detail::status_modal::refresh_open(
        &mut slot, &model, &ctx
    ));
    assert_eq!(slot.as_ref().map(|o| o.title()), Some("Usage"));
}

#[test]
fn tall_sections_popup_scrolls() {
    // A popup whose stacked height exceeds the SCREEN scrolls by row. The box
    // height must come from `sections()`'s own clamp — this test used to force
    // `ov.rows = 10` by hand, which meant the real clamp was never exercised and
    // a genuinely tall popup silently clipped with `scroll_max() == 0`.
    let secs = vec![Section::KeyVal(
        (0..30)
            .map(|i| (format!("k{i}"), format!("v{i}"), Tok::Slot(S::Text)))
            .collect(),
    )];
    let short = Rect::full(80, 13); // drawable content height = 13 - 3 = 10
    let mut ov = sections("Tall", 30, secs, Placement::Center, short);
    assert_eq!(ov.rows, 10, "box height must clamp to the screen");
    assert!(ov.content_rows() > ov.rows);
    for _ in 0..100 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    }
    assert_eq!(ov.scroll, ov.content_rows() - ov.rows);
    for _ in 0..100 {
        ov.handle_key(&KeyCode::UpArrow, Modifiers::NONE);
    }
    assert_eq!(ov.scroll, 0);
}

#[test]
fn sections_popup_that_fits_does_not_scroll() {
    let secs = vec![Section::KeyVal(
        (0..5)
            .map(|i| (format!("k{i}"), format!("v{i}"), Tok::Slot(S::Text)))
            .collect(),
    )];
    let ov = sections("Short", 30, secs, Placement::Center, Rect::full(80, 40));
    assert_eq!(ov.rows, 5);
    assert_eq!(ov.scroll_max(), 0);
}

/// A heading, a 20-row keyval, then a 30-row table with a row cursor: every
/// row but #1 has an Enter action; every row has `x`.
fn cursor_stack() -> SectionsDetail {
    let rows = (0..30)
        .map(|i| RowActs {
            id: format!("r{i}"),
            enter: (i != 1).then(|| DetailAction::OpenUrl(format!("u{i}"))),
            keys: vec![('x', DetailAction::CopyLine(format!("c{i}")))],
        })
        .collect();
    SectionsDetail {
        sections: vec![
            Section::Heading {
                label: "top".into(),
                note: None,
            },
            Section::KeyVal(
                (0..20)
                    .map(|i| (format!("k{i}"), format!("v{i}"), Tok::Slot(S::Text)))
                    .collect(),
            ),
            Section::Table(TableSection {
                header: vec!["name".into()],
                rows: (0..30)
                    .map(|i| vec![Cell::Text(format!("row{i}"), Tok::Slot(S::Text))])
                    .collect(),
                sel: None,
            }),
        ],
        cursor: Some(SectionsCursor { table: 2, rows }),
    }
}

fn cursor_table_sel(ov: &DetailOverlay) -> Option<usize> {
    let DetailContent::Sections(d) = &ov.content else {
        panic!("sectioned");
    };
    match &d.sections[2] {
        Section::Table(t) => t.sel,
        _ => panic!("table"),
    }
}

/// The cursor row's stacked offset: heading 1 + keyval 20 + table header 1.
fn cursor_row_offset(sel: usize) -> usize {
    22 + sel
}

#[test]
fn sections_cursor_moves_sets_sel_and_scroll_follows() {
    let short = Rect::full(80, 13); // box height 10
    let mut ov = sections_detail("Rows", 30, cursor_stack(), Placement::Center, short);
    assert!(ov.actionable());
    assert_eq!(ov.rows, 10);
    // The gutter is horizontal: the stacked height is unchanged.
    assert_eq!(ov.content_rows(), 1 + 20 + 1 + 30);
    assert_eq!(cursor_table_sel(&ov), Some(0), "cursor painted from open");
    // The first cursor row is scrolled into view on open.
    let off = cursor_row_offset(0);
    assert!(
        ov.scroll <= off && off < ov.scroll + ov.rows,
        "{}",
        ov.scroll
    );

    for _ in 0..5 {
        assert_eq!(
            ov.handle_key(&KeyCode::Char('j'), Modifiers::NONE),
            DetailOutcome::Pending
        );
    }
    assert_eq!(ov.sel, 5);
    assert_eq!(cursor_table_sel(&ov), Some(5));
    let off = cursor_row_offset(5);
    assert!(ov.scroll <= off && off < ov.scroll + ov.rows);

    for _ in 0..100 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    }
    assert_eq!(ov.sel, 29, "clamped to the last row");
    assert_eq!(ov.scroll, ov.scroll_max(), "last row at the bottom edge");
    for _ in 0..100 {
        ov.handle_key(&KeyCode::UpArrow, Modifiers::NONE);
    }
    assert_eq!(ov.sel, 0);
    assert_eq!(cursor_table_sel(&ov), Some(0));
    let off = cursor_row_offset(0);
    assert!(ov.scroll <= off && off < ov.scroll + ov.rows);
    ov.handle_key(&KeyCode::PageDown, Modifiers::NONE);
    assert_eq!(ov.sel, 8);
}

#[test]
fn sections_cursor_on_its_last_row_scrolls_to_trailing_sections() {
    let mut detail = cursor_stack();
    detail.sections.push(Section::KeyVal(
        (0..10)
            .map(|i| (format!("t{i}"), format!("v{i}"), Tok::Slot(S::Text)))
            .collect(),
    ));
    let mut ov = sections_detail("Rows", 30, detail, Placement::Center, Rect::full(80, 13));
    for _ in 0..100 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    }
    assert_eq!(ov.sel, 29);
    assert_eq!(
        ov.scroll,
        ov.scroll_max(),
        "the trailing keyval is reachable"
    );
    ov.handle_key(&KeyCode::UpArrow, Modifiers::NONE);
    assert_eq!(ov.sel, 28);
    let off = cursor_row_offset(28);
    assert!(ov.scroll <= off && off < ov.scroll + ov.rows);
}

#[test]
fn sections_click_uses_the_scrolled_cursor_table_row() {
    let screen = Rect::full(40, 8);
    let rows = (0..6)
        .map(|i| RowActs {
            id: format!("worktree-{i}"),
            enter: Some(DetailAction::FocusWorktree(format!("/wt/{i}"))),
            keys: Vec::new(),
        })
        .collect();
    let table = Section::Table(TableSection {
        header: vec!["worktree".into()],
        rows: (0..6)
            .map(|i| vec![Cell::Text(format!("wt-{i}"), Tok::Slot(S::Text))])
            .collect(),
        sel: Some(2),
    });
    let mut overlay = sections_detail(
        "Attribution",
        30,
        SectionsDetail {
            sections: vec![
                Section::Heading {
                    label: "by workspace".into(),
                    note: None,
                },
                table,
            ],
            cursor: Some(SectionsCursor { table: 1, rows }),
        },
        Placement::Center,
        screen,
    );
    overlay.sel = 2;
    overlay.scroll = 3;
    let inner = overlay.inner_rect(screen).expect("popup interior");

    assert_eq!(
        overlay.handle_click(inner.x + 1, inner.y + 1, screen),
        DetailOutcome::Act(DetailAction::FocusWorktree("/wt/2".into()))
    );
}

#[test]
fn wheel_scroll_keeps_sections_cursor_on_the_painted_row() {
    // The wheel used to copy the stacked scroll offset straight into `sel`
    // without mirroring it into the table, so the highlighted row and the row
    // Enter / `x` acted on diverged (a fleet `d` could tear down the wrong VM).
    let short = Rect::full(80, 13); // box height 10
    let mut ov = sections_detail("Rows", 30, cursor_stack(), Placement::Center, short);
    for _ in 0..20 {
        assert_eq!(ov.handle_wheel(1, short), DetailOutcome::Pending);
    }
    let painted = cursor_table_sel(&ov).expect("cursor painted");
    assert_eq!(ov.sel, painted, "acted-on row must be the painted row");
    let off = cursor_row_offset(ov.sel);
    assert!(
        ov.scroll <= off && off < ov.scroll + ov.rows,
        "cursor row scrolled out of view: scroll {} sel {}",
        ov.scroll,
        ov.sel
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::CopyLine(format!("c{painted}")))
    );
}

#[test]
fn wheel_past_the_cursor_table_suppresses_row_actions_until_it_is_back() {
    let mut detail = cursor_stack();
    detail.sections.push(Section::KeyVal(
        (0..10)
            .map(|i| (format!("t{i}"), format!("v{i}"), Tok::Slot(S::Text)))
            .collect(),
    ));
    let short = Rect::full(80, 13);
    let mut ov = sections_detail("Rows", 30, detail, Placement::Center, short);
    for _ in 0..200 {
        ov.handle_wheel(1, short);
    }
    assert_eq!(ov.scroll, ov.scroll_max());
    assert!(cursor_row_offset(ov.sel) < ov.scroll, "table is off screen");
    assert_eq!(
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE),
        DetailOutcome::Pending,
        "a row action fired on a row nobody can see"
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Pending
    );
    // 52 - 30 = 22: the window starts on the table's first row again.
    for _ in 0..30 {
        ov.handle_wheel(-1, short);
    }
    assert!(matches!(
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::CopyLine(_))
    ));
}

#[test]
fn wheel_scroll_never_parks_list_cursor_on_a_group_header() {
    let mut rows = Vec::new();
    for g in 0..4 {
        rows.push(DetailRow::header(format!("group {g}")));
        for i in 0..6 {
            rows.push(
                DetailRow::new(Tok::Slot(S::Text), "·", format!("g{g}-{i}"))
                    .on_enter(DetailAction::OpenUrl(format!("u{g}-{i}"))),
            );
        }
    }
    let mut ov = list("Grouped", rows, "", 60, 8);
    let screen = screen();
    // 7 notches puts the window's first row on the `group 1` header.
    for _ in 0..7 {
        ov.handle_wheel(1, screen);
    }
    assert_eq!(ov.scroll, 7);
    let DetailContent::List(l) = &ov.content else {
        panic!("list");
    };
    assert!(!l.rows[ov.sel].header, "cursor parked on a header row");
    assert_eq!(ov.sel, 8);
}

#[test]
fn sections_cursor_enter_and_keys_fire_the_selected_row() {
    let mut ov = sections_detail(
        "Rows",
        30,
        cursor_stack(),
        Placement::Center,
        Rect::full(80, 40),
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Act(DetailAction::OpenUrl("u0".into()))
    );
    ov.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
    ov.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
    assert_eq!(
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::CopyLine("c2".into()))
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Char('z'), Modifiers::NONE),
        DetailOutcome::Pending,
        "an unbound char does nothing"
    );
    // Row 1 has no Enter: it falls through to the popup's plain Enter —
    // close without a monitor tab, expand into it with one.
    ov.handle_key(&KeyCode::Char('k'), Modifiers::NONE);
    assert_eq!(ov.sel, 1);
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Close
    );
    ov.monitor_tab = Some(crate::monitor::MonitorTab::Cpu);
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Act(DetailAction::OpenMonitor {
            tab: crate::monitor::MonitorTab::Cpu,
            filter: None,
        })
    );
    // `M` still expands from any row.
    ov.handle_key(&KeyCode::Char('j'), Modifiers::NONE);
    assert_eq!(
        ov.handle_key(&KeyCode::Char('M'), Modifiers::NONE),
        DetailOutcome::Act(DetailAction::OpenMonitor {
            tab: crate::monitor::MonitorTab::Cpu,
            filter: None,
        })
    );
}

#[test]
fn sections_without_a_cursor_are_unchanged() {
    let mut detail = cursor_stack();
    detail.cursor = None;
    let mut ov = sections_detail("Plain", 30, detail, Placement::Center, Rect::full(80, 13));
    assert!(!ov.actionable());
    assert_eq!(cursor_table_sel(&ov), None, "no gutter, no cursor row");
    assert_eq!(ov.scroll, 0);
    ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    assert_eq!(ov.scroll, 1, "j scrolls the stack");
    assert_eq!(ov.sel, 0);
    assert_eq!(
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE),
        DetailOutcome::Pending
    );
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Close
    );
}

#[test]
fn sections_cursor_keeps_row_identity_across_set_sections() {
    let mut ov = sections_detail(
        "Rows",
        30,
        cursor_stack(),
        Placement::Center,
        Rect::full(80, 40),
    );
    for _ in 0..4 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    }
    // r0..r2 vanish: r4 is now index 1.
    let mut fresh = cursor_stack();
    if let Some(c) = fresh.cursor.as_mut() {
        c.rows.drain(..3);
    }
    if let Section::Table(t) = &mut fresh.sections[2] {
        t.rows.drain(..3);
    }
    ov.set_sections(fresh);
    assert_eq!(ov.sel, 1);
    assert_eq!(cursor_table_sel(&ov), Some(1));
    // An unknown row id clamps into range.
    ov.sel = 26;
    let mut short = cursor_stack();
    if let Some(c) = short.cursor.as_mut() {
        c.rows.truncate(2);
        c.rows.iter_mut().for_each(|r| r.id.push('!'));
    }
    if let Section::Table(t) = &mut short.sections[2] {
        t.rows.truncate(2);
    }
    ov.set_sections(short);
    assert_eq!(ov.sel, 1);
    assert_eq!(cursor_table_sel(&ov), Some(1));
}

#[test]
fn fleet_down_closes_the_overlay() {
    let action = DetailAction::FleetDown {
        worktree: "/wt/a".into(),
        label: "fly/tg-a".into(),
        stop: false,
    };
    assert!(!action.keeps_overlay());
}

#[test]
fn grid_height_is_row_major_ceil() {
    let cells: Vec<_> = (0..8)
        .map(|i| (format!("k{i}"), format!("v{i}"), Tok::Slot(S::Text)))
        .collect();
    assert_eq!(Section::Grid { cols: 3, cells }.height(), 3);
    let one = vec![("k".to_string(), "v".to_string(), Tok::Slot(S::Text))];
    assert_eq!(
        Section::Grid {
            cols: 2,
            cells: one
        }
        .height(),
        1
    );
    // A degenerate column count must not divide by zero.
    assert_eq!(
        Section::Grid {
            cols: 0,
            cells: vec![],
        }
        .height(),
        0
    );
}

#[test]
fn grid_sizes_each_column_independently() {
    // Column 0 holds short values, column 1 a very long one. Column 1's width
    // must not pad column 0 (that is the whole point of the grid over KeyVal).
    let cells = vec![
        ("a".into(), "1".into(), Tok::Slot(S::Text)),
        ("b".into(), "x".repeat(40), Tok::Slot(S::Text)),
        ("cc".into(), "22".into(), Tok::Slot(S::Text)),
        ("d".into(), "y".into(), Tok::Slot(S::Text)),
    ];
    let (kw, vw) = crate::sections::grid_widths(2, &cells);
    assert_eq!(kw, vec![2, 1], "keys: max('a','cc')=2, max('b','d')=1");
    assert_eq!(vw, vec![2, 40], "values sized per column");
}

#[test]
fn grid_uses_display_width_not_char_count() {
    // A CJK glyph is two cells wide; padding by char count would misalign.
    let cells = vec![
        ("k".into(), "日本".into(), Tok::Slot(S::Text)),
        ("k2".into(), "ab".into(), Tok::Slot(S::Text)),
    ];
    let (_, vw) = crate::sections::grid_widths(1, &cells);
    assert_eq!(vw, vec![4], "two wide glyphs occupy four cells");
}

#[test]
fn grid_drops_columns_that_would_overflow() {
    // Three columns of ~20 cells each into a 24-cell box: only the first fits,
    // and nothing may be drawn past the clip.
    let cells: Vec<_> = (0..6)
        .map(|i| (format!("key{i}"), "v".repeat(16), Tok::Slot(S::Text)))
        .collect();
    let sec = Section::Grid { cols: 3, cells };
    let secs = vec![sec];
    let sc = Rect::full(40, 20);
    let ov = sections("Grid", 24, secs, Placement::Center, sc);
    let mut s = Surface::new(40, 20);
    ov.render(&mut s, sc);
    let text = s.screen_chars_to_string();
    assert!(text.contains("key0"), "first column must draw:\n{text}");
    assert!(
        !text.contains("key1"),
        "second column must be dropped, not wrapped:\n{text}"
    );
    // Still readable — a dropped column must not corrupt the row.
    assert!(seg::text_contrast_violations(&mut s, 3.0).is_empty());
}

// --- the calendar popup ------------------------------------------------

/// The rendered popup as plain text.
fn calendar_text(screen: Rect) -> String {
    let hist = TelemetryHistory::default();
    let ctx = StatusCtx::new_for_test_on(&hist, screen);
    let ov = open_detail_for(
        &BarItemId::Widget("date".into()),
        // A masthead item: the popup drops downward from it.
        Rect {
            x: screen.cols.saturating_sub(20),
            y: 0,
            cols: 8,
            rows: 1,
        },
        &FrameModel::default(),
        &ctx,
    )
    .expect("date widget has a detail view");
    let mut s = Surface::new(screen.cols, screen.rows);
    ov.render(&mut s, screen);
    s.screen_chars_to_string()
}

#[test]
fn the_date_widget_opens_a_calendar_with_a_month_grid_and_clocks() {
    let text = calendar_text(Rect::full(120, 40));
    assert!(text.contains("Calendar"), "title missing:\n{text}");
    // The weekday header row proves it is a real grid, not a keyval box.
    assert!(text.contains("Mo"), "weekday header missing:\n{text}");
    assert!(text.contains("Su"), "weekday header missing:\n{text}");
    // The home clock row is synthesized even with nothing configured, so the
    // block is never empty.
    assert!(
        text.contains("WORLD CLOCKS"),
        "clock block missing:\n{text}"
    );
    assert!(text.contains("local"), "home clock row missing:\n{text}");
    // The month name and year come from the cursor, not a hard-coded string.
    let now = chrono::Utc::now();
    let year = now.format("%Y").to_string();
    assert!(text.contains(&year), "current year missing:\n{text}");
}

#[test]
fn the_calendar_marks_today_and_navigates_without_a_round_trip() {
    let hist = TelemetryHistory::default();
    let screen = Rect::full(120, 40);
    let ctx = StatusCtx::new_for_test_on(&hist, screen);
    let mut ov = open_detail_for(
        &BarItemId::Widget("clock".into()),
        Rect {
            x: 100,
            y: 0,
            cols: 5,
            rows: 1,
        },
        &FrameModel::default(),
        &ctx,
    )
    .expect("clock widget has a detail view");

    let before = {
        let mut s = Surface::new(120, 40);
        ov.render(&mut s, screen);
        s.screen_chars_to_string()
    };
    // Paging a month must repaint immediately — no source is configured, so it
    // must not even ask for a fetch.
    let out = ov.handle_key(&KeyCode::Char(']'), Modifiers::NONE);
    assert_eq!(
        out,
        DetailOutcome::Pending,
        "month paging never round-trips"
    );
    let after = {
        let mut s = Surface::new(120, 40);
        ov.render(&mut s, screen);
        s.screen_chars_to_string()
    };
    assert_ne!(before, after, "the grid must actually change");

    // `t` returns to today, restoring the original frame exactly.
    assert_eq!(
        ov.handle_key(&KeyCode::Char('t'), Modifiers::NONE),
        DetailOutcome::Pending
    );
    let back = {
        let mut s = Surface::new(120, 40);
        ov.render(&mut s, screen);
        s.screen_chars_to_string()
    };
    assert_eq!(before, back, "`t` returns to the starting month");

    // Esc and q both close.
    assert_eq!(
        ov.handle_key(&KeyCode::Char('q'), Modifiers::NONE),
        DetailOutcome::Close
    );
}

#[test]
fn a_terminal_too_narrow_for_a_grid_falls_back_to_a_readout() {
    // A grid whose HEADER doesn't fit is worse than no grid: the month title is
    // what you navigate by, and truncating it to `h…` leaves nothing usable. So
    // the threshold is about the header, not the 21-cell tightest grid.
    for cols in [24usize, 28, 32] {
        let text = calendar_text(Rect::full(cols, 14));
        assert!(
            text.contains("Date & time"),
            "no fallback at {cols}:\n{text}"
        );
        assert!(
            !text.contains("WORLD CLOCKS"),
            "grid drawn too narrow at {cols}:\n{text}"
        );
        // From 28 columns up both labels survive. A key/value row gives the
        // VALUE the space it asks for and truncates the key, so an over-long
        // date would otherwise delete its own label — the value shortens
        // instead. At 24 there is genuinely no room for a label *and* a date,
        // and the title is all the box can honestly carry.
        if cols >= 28 {
            assert!(
                text.contains("date"),
                "fallback lost its label at {cols}:\n{text}"
            );
            assert!(
                text.contains("time"),
                "fallback lost its label at {cols}:\n{text}"
            );
        }
    }
}

#[test]
fn a_moderately_narrow_terminal_gets_a_grid_without_the_today_chip() {
    // Between the two thresholds: the grid is worth drawing, but the chip would
    // collide with the title, so it is dropped rather than truncating either.
    let text = calendar_text(Rect::full(44, 24));
    assert!(text.contains("Mo"), "expected a grid:\n{text}");
    assert!(
        !text.contains("today"),
        "the chip should be dropped at this width:\n{text}"
    );
    // Wide enough, and it comes back.
    let wide = calendar_text(Rect::full(120, 40));
    assert!(
        wide.contains("today"),
        "the chip should return when it fits"
    );
}

#[test]
fn the_calendar_renders_on_an_ascii_only_terminal() {
    // Degradation happens at the draw sites via `caps::active_glyphs()`; a
    // non-Unicode terminal must get a readable grid, not mojibake.
    let text =
        crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
            calendar_text(Rect::full(120, 40))
        });
    assert!(text.contains("Calendar"));
    assert!(
        text.is_ascii(),
        "non-ASCII output on an ASCII terminal:\n{text}"
    );
}

// --- the calendar popup's weather block ---------------------------------

/// A reading `age_secs` old, with a three-day forecast strip.
fn wx_snapshot(age_secs: i64) -> thegn_core::weather::WeatherSnapshot {
    use thegn_core::weather::{ForecastDay, Sky, Units, WeatherSnapshot};
    let today = chrono::Utc::now().date_naive();
    WeatherSnapshot {
        provider: "wttr_in".into(),
        place: "Berlin".into(),
        sky: Sky::Partly,
        description: "Partly cloudy".into(),
        temp: 18.0,
        feels_like: 17.0,
        hi: 22.0,
        lo: 11.0,
        humidity_pct: 41,
        wind: 12.0,
        units: Units::Metric,
        fetched_at: chrono::Utc::now().timestamp() - age_secs,
        forecast: (1..=3)
            .map(|d| ForecastDay {
                date: today + chrono::Duration::days(d),
                hi: 20.0 + d as f32,
                lo: 10.0 + d as f32,
                sky: Sky::Clear,
            })
            .collect(),
    }
}

/// Open the calendar popup for a model, from the `date` widget.
fn open_calendar(model: &FrameModel, screen: Rect) -> DetailOverlay {
    let hist = TelemetryHistory::default();
    let ctx = StatusCtx::new_for_test_on(&hist, screen);
    open_detail_for(
        &BarItemId::Widget("date".into()),
        Rect {
            x: screen.cols.saturating_sub(20),
            y: 0,
            cols: 8,
            rows: 1,
        },
        model,
        &ctx,
    )
    .expect("date widget has a detail view")
}

/// The popup's sections, in draw order.
fn cal_sections(ov: &DetailOverlay) -> Vec<Section> {
    let DetailContent::Calendar(c) = &ov.content else {
        panic!("not a calendar popup");
    };
    calendar::render::sections_of(&c.st)
}

/// Just the heading labels, which is what block order reduces to. Spacers are
/// empty headings; they are layout, not blocks.
fn cal_headings(ov: &DetailOverlay) -> Vec<String> {
    cal_sections(ov)
        .into_iter()
        .filter_map(|s| match s {
            Section::Heading { label, .. } if !label.is_empty() => Some(label),
            _ => None,
        })
        .collect()
}

/// A model carrying `snap` plus the shipped `[weather]` knobs.
fn weather_model(snap: Option<thegn_core::weather::WeatherSnapshot>) -> FrameModel {
    FrameModel {
        weather: snap,
        weather_cfg: thegn_core::config_weather::WeatherConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn the_popup_has_no_weather_block_without_a_reading() {
    // `[weather]` off means no reading is ever delivered, so this IS the
    // disabled case — and it is the guard that keeps every recorded e2e
    // baseline valid: with no weather the popup must be exactly what it was.
    let scr = Rect::full(120, 40);
    let plain = open_calendar(&FrameModel::default(), scr);
    assert_eq!(
        cal_headings(&plain),
        vec!["WORLD CLOCKS".to_string()],
        "an off-by-default feature must add no block"
    );
    // The width the popup has always asked for: max(grid 34, label+30, 44).
    // Widening it unconditionally would shift every e2e baseline.
    assert_eq!(plain.cols, 44);

    let mut s = Surface::new(scr.cols, scr.rows);
    plain.render(&mut s, scr);
    let text = s.screen_chars_to_string();
    assert!(!text.contains("WEATHER"), "no weather block:\n{text}");
}

#[test]
fn the_weather_block_renders_above_the_world_clocks() {
    let scr = Rect::full(120, 40);
    let ov = open_calendar(&weather_model(Some(wx_snapshot(0))), scr);
    // Weather is "here, right now"; the clocks are "elsewhere, right now".
    // That order reads correctly and keeps the clocks anchored at the bottom
    // where existing users expect them.
    assert_eq!(
        cal_headings(&ov),
        vec!["WEATHER \u{00b7} Berlin".to_string(), "WORLD CLOCKS".into()]
    );

    let mut s = Surface::new(scr.cols, scr.rows);
    ov.render(&mut s, scr);
    let text = s.screen_chars_to_string();
    let wx_at = text.find("WEATHER").expect("weather block drawn");
    let clocks_at = text.find("WORLD CLOCKS").expect("clock block drawn");
    assert!(wx_at < clocks_at, "weather sits above the clocks:\n{text}");
    // The reading itself, not just its heading.
    assert!(text.contains("18\u{00b0}C"), "temperature:\n{text}");
    assert!(text.contains("feels 17\u{00b0}C"), "feels-like:\n{text}");
    assert!(
        text.contains("H 22\u{00b0}C L 11\u{00b0}C"),
        "hi/lo:\n{text}"
    );
    assert!(text.contains("41%"), "humidity:\n{text}");
    assert!(text.contains("12 km/h"), "wind:\n{text}");
}

#[test]
fn a_stale_reading_dates_the_weather_heading() {
    let cfg = thegn_core::config_weather::WeatherConfig::default();
    let scr = Rect::full(120, 40);
    // Fresh: no note at all — a current reading says nothing about its age.
    let fresh = open_calendar(&weather_model(Some(wx_snapshot(0))), scr);
    let DetailContent::Calendar(_) = &fresh.content else {
        unreachable!()
    };
    let note = |ov: &DetailOverlay| -> Option<String> {
        cal_sections(ov).into_iter().find_map(|s| match s {
            Section::Heading { label, note } if label.starts_with("WEATHER") => note,
            _ => None,
        })
    };
    assert_eq!(note(&fresh), None);

    let stale = open_calendar(
        &weather_model(Some(wx_snapshot(cfg.stale_after_secs as i64 + 60))),
        scr,
    );
    assert_eq!(note(&stale).as_deref(), Some("3h ago"));
}

/// The end of the untrusted-text chain: a hostile `j1` body paints inside the
/// popup and nowhere else, and does not take the renderer down.
///
/// Driven through `decode_wttr_j1` rather than a hand-built snapshot, because
/// the decode is where the guarantee lives (`weather::safe_text`) and the whole
/// chain from body to cells is what this pins. Without that filter this case
/// panicked in `seg::draw_line` — control characters count 0 cells to
/// `take_cols` but 1 to `UnicodeWidthStr`, so an over-wide row underflowed the
/// pad — and a `\r` in `place` reset termwiz's column mid-`Change::Text`,
/// painting the tail at column 0 over whatever chrome was there.
#[test]
fn a_hostile_provider_body_cannot_paint_outside_the_popup() {
    let scr = Rect::full(120, 40);
    let body = format!(
        r#"{{"current_condition":[{{"temp_C":"18","weatherCode":"116",
             "weatherDesc":[{{"value":"Sunny[31m\nPWNED{}"}}]}}],
           "nearest_area":[{{"areaName":[{{"value":"Berlin\r\nZAP"}}]}}]}}"#,
        "x".repeat(4096)
    );
    let snap = thegn_core::weather::decode_wttr_j1(
        &body,
        thegn_core::weather::Units::Metric,
        chrono::Utc::now().timestamp(),
    )
    .expect("a hostile but well-formed body still decodes");
    let ov = open_calendar(&weather_model(Some(snap)), scr);
    let mut s = Surface::new(scr.cols, scr.rows);
    ov.render(&mut s, scr);
    let text = s.screen_chars_to_string();
    // The popup is drawn, and a 4 KiB description cannot size it past the
    // screen…
    assert!(text.contains("WEATHER"), "{text}");
    assert!(
        ov.cols <= scr.cols,
        "popup wider than the screen: {}",
        ov.cols
    );
    // …and every column left of the popup's own left border is untouched. That
    // region is what a `\r`/`\n` in the provider's text used to reach.
    let left = text
        .lines()
        .find_map(|l| l.find('\u{256d}'))
        .expect("the popup's top-left corner");
    for (n, line) in text.lines().enumerate() {
        let outside: String = line.chars().take(left).collect();
        assert!(
            outside.trim().is_empty(),
            "row {n} painted outside the popup: {outside:?}\n{text}"
        );
    }
}

#[test]
fn an_expired_reading_suppresses_the_block() {
    let cfg = thegn_core::config_weather::WeatherConfig::default();
    let scr = Rect::full(120, 40);
    let ov = open_calendar(
        &weather_model(Some(wx_snapshot(cfg.hard_expiry_secs as i64 + 60))),
        scr,
    );
    // Gone entirely, not an empty block: yesterday's sky is worse than none.
    assert_eq!(cal_headings(&ov), vec!["WORLD CLOCKS".to_string()]);
    // …and the popup goes back to its default width, so nothing else shifts.
    assert_eq!(ov.cols, 44);
}

#[test]
fn the_forecast_strip_respects_show_forecast_and_forecast_days() {
    let scr = Rect::full(120, 40);
    // The weather table's rows: 1 current-conditions row + N forecast rows.
    let wx_rows = |ov: &DetailOverlay| -> usize {
        let secs = cal_sections(ov);
        let at = secs
            .iter()
            .position(
                |s| matches!(s, Section::Heading { label, .. } if label.starts_with("WEATHER")),
            )
            .expect("weather block present");
        match &secs[at + 1] {
            Section::Table(t) => t.rows.len(),
            _ => panic!("the weather heading is not followed by its table"),
        }
    };
    let model = |show: bool, days: usize| FrameModel {
        weather: Some(wx_snapshot(0)),
        weather_cfg: thegn_core::config_weather::WeatherConfig {
            enabled: true,
            show_forecast: show,
            forecast_days: days,
            ..Default::default()
        },
        ..Default::default()
    };

    assert_eq!(
        wx_rows(&open_calendar(&model(false, 3), scr)),
        1,
        "strip off"
    );
    assert_eq!(
        wx_rows(&open_calendar(&model(true, 0), scr)),
        1,
        "zero days"
    );
    assert_eq!(wx_rows(&open_calendar(&model(true, 2), scr)), 3, "capped");
    // Asking for more days than the provider returned yields what it returned,
    // never padding.
    assert_eq!(wx_rows(&open_calendar(&model(true, 9), scr)), 4);
}

#[test]
fn the_agenda_hit_test_still_finds_the_agenda() {
    use chrono::Datelike;
    use thegn_core::calendar::{CalEvent, EventTime};
    // The specific regression the new `Section::Table` could cause: `hit()`
    // keys the agenda off "the first table after the grid", so a table drawn
    // ahead of the agenda would steal every agenda click.
    let scr = Rect::full(120, 40);
    let hist = TelemetryHistory::default();
    let today = chrono::Utc::now().date_naive();
    let mut docs = crate::calendar_docs::CalendarDocs::default();
    docs.ui.has_sources = true;
    docs.loaded.insert((today.year(), today.month()));
    docs.events.insert(
        today,
        vec![std::sync::Arc::new(CalEvent::new(
            "1",
            "standup",
            EventTime::Date { date: today },
            EventTime::Date { date: today },
        ))],
    );
    let ctx = StatusCtx {
        cal: &docs,
        ..StatusCtx::new_for_test_on(&hist, scr)
    };
    let ov = open_detail_for(
        &BarItemId::Widget("date".into()),
        Rect {
            x: 100,
            y: 0,
            cols: 8,
            rows: 1,
        },
        &weather_model(Some(wx_snapshot(0))),
        &ctx,
    )
    .expect("date widget has a detail view");

    let DetailContent::Calendar(c) = &ov.content else {
        panic!("not a calendar popup")
    };
    // Both tables are present, agenda first.
    let tables: Vec<usize> = calendar::render::sections_of(&c.st)
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, Section::Table(_)))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(tables.len(), 3, "agenda, weather and clocks tables");

    // Walk the sections the way the renderer does and click the agenda's row.
    let inner = Rect {
        x: 0,
        y: 0,
        cols: ov.cols,
        rows: 40,
    };
    let mut y = inner.y;
    let mut agenda_y = None;
    for (i, sec) in calendar::render::sections_of(&c.st).iter().enumerate() {
        if i == tables[0] {
            agenda_y = Some(y);
        }
        y += sec.height();
    }
    let agenda_y = agenda_y.expect("agenda table located");
    assert_eq!(
        calendar::hit(inner, 0, &c.st, inner.x + 2, agenda_y),
        Some(calendar::layout::CalHit::AgendaRow(0)),
        "a click on the agenda's first row still selects that event"
    );
}

#[test]
fn memory_popup_breakdown_has_available_then_optional_free() {
    let model = FrameModel {
        stats: thegn_metrics::StatsSnapshot {
            mem_gib: Some((8.0, 32.0)),
            mem_free_gib: Some(3.0),
            ..Default::default()
        },
        ..Default::default()
    };
    let hist = TelemetryHistory::default();
    let ov = open_detail_for(
        &BarItemId::Widget("mem".into()),
        item_at(0),
        &model,
        &StatusCtx::new_for_test(&hist),
    )
    .expect("memory widget has a detail view");
    let DetailContent::Sections(detail) = &ov.content else {
        panic!("expected sectioned memory popup");
    };
    let rows = detail
        .sections
        .iter()
        .find_map(|section| match section {
            Section::KeyVal(rows) => Some(rows),
            _ => None,
        })
        .expect("memory breakdown");
    let keys: Vec<&str> = rows.iter().map(|(key, _, _)| key.as_str()).collect();
    assert_eq!(keys, ["used", "available", "free"]);
    assert_eq!(rows[0].1, "8.0G of 32G");
}

fn mq_test_row(status: &str) -> thegn_core::db::MergeQueueRow {
    thegn_core::db::MergeQueueRow {
        worktree: "/wt/a".into(),
        branch: "feat".into(),
        target_branch: "main".into(),
        status: status.into(),
        queued_at: 1,
        updated_at: 1,
        result_oid: None,
        conflict_paths: None,
        error_detail: None,
        location: String::new(),
        agent_attempts: 0,
        isolated: false,
    }
}

#[test]
fn mq_row_unknown_status_note_is_sanitized_and_has_no_retry() {
    let row = super::mq_row(
        &mq_test_row("bogus\u{1b}[31m"),
        crate::caps::active_glyphs(),
    );
    let note = row
        .note
        .as_deref()
        .expect("unknown status has an explanatory note");
    assert!(note.contains("unrecognised queue status"));
    assert!(!note.contains('\u{1b}'));
    assert!(!row.actions.iter().any(|(key, _)| matches!(key, 'r' | 'l')));
}

#[test]
fn mq_row_verbs_follow_the_typed_status_table() {
    use thegn_core::attention::MqStatus;

    for status in MqStatus::ALL {
        let row = super::mq_row(&mq_test_row(status.as_str()), crate::caps::active_glyphs());
        assert_eq!(
            row.actions.iter().any(|(key, _)| *key == 'r'),
            status.is_held(),
            "retry action for {}",
            status.as_str()
        );
        assert_eq!(
            row.actions.iter().any(|(key, _)| *key == 'l'),
            status == MqStatus::Ready,
            "land action for {}",
            status.as_str()
        );
        assert!(
            row.actions.iter().any(|(key, _)| *key == 'x'),
            "remove action for {}",
            status.as_str()
        );
    }
}

#[test]
fn mq_row_identity_drift_label_replaces_environment_label() {
    let mut row = mq_test_row("agent_blocked");
    row.error_detail = Some(thegn_core::merge_identity_drift::candidate_drift_detail(
        "registration changed",
    ));
    let row = super::mq_row(&row, crate::caps::active_glyphs());
    let note = row.note.as_deref().unwrap();
    assert!(note.contains("identity drift — "));
    assert!(!note.contains("environment/policy blocked"));

    let mut row = mq_test_row("agent_blocked");
    row.error_detail = Some(thegn_core::merge_identity_drift::candidate_drift_detail(
        "registration changed \u{1b}[31m",
    ));
    let row = super::mq_row(&row, crate::caps::active_glyphs());
    let note = row.note.as_deref().unwrap();
    assert!(!note.contains('\u{1b}'));
}

#[test]
fn enter_on_a_notification_shows_its_full_text_in_place() {
    let long = format!("spawn failed: {} end-marker", "word ".repeat(60));
    let mut n = notif(NotificationKind::LogError, "pane", &long, 5);
    n.worktree_path = "/wt/a".into();
    let model = notif_model(vec![n], vec![]);
    let mut ov = open_notifications(&model);
    assert_eq!(
        ov.handle_key(&KeyCode::Enter, Modifiers::NONE),
        DetailOutcome::Pending
    );
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    let all = l
        .rows
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(all.contains("end-marker"), "full text shown: {all}");
    assert!(all.contains("jump to worktree"));
    assert_eq!(ov.title(), "Notification");
}

/// Open the notifications surface on a `cols × rows` terminal.
fn open_notifications_on(model: &FrameModel, cols: usize, rows: usize) -> DetailOverlay {
    let hist = TelemetryHistory::default();
    let screen = Rect {
        x: 0,
        y: 0,
        cols,
        rows,
    };
    open_detail_for(
        &BarItemId::Badge(BarBadge::Notifications),
        item_at(39),
        model,
        &StatusCtx::new_for_test_on(&hist, screen),
    )
    .expect("notifications always opens")
}

/// THE-3440: a resize after opening notifications must update the cap used by
/// the in-place log drill, so the tail cursor follows the viewport actually drawn.
#[test]
fn log_drill_uses_resized_screen_clamp() {
    let lines: Vec<LogLine> = (0..40).map(|i| err_line(&format!("boom {i}"))).collect();
    let model = notif_model(
        vec![notif(
            NotificationKind::LogError,
            "log:thegn",
            "40 errors in thegn.log",
            5,
        )],
        lines,
    );
    let mut ov = open_notifications_on(&model, 80, 24);
    assert_eq!(
        ov.handle_key_on_screen(
            &KeyCode::Enter,
            Modifiers::NONE,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 12,
            },
        ),
        DetailOutcome::Pending
    );
    assert!(matches!(ov.content, DetailContent::Log(_)));
    assert_eq!(ov.rows, 12 - 3, "clamped to screen − 3");
    let viewport = ov
        .inner_rect(Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 12,
        })
        .unwrap();
    assert_eq!(viewport.rows, 9, "viewport drawn at the resized height");
    // Tail-pinned: the last match sits on the last drawn body row.
    assert_eq!(ov.sel, 39);
    assert_eq!(ov.scroll, 40 - ov.visible_rows());
    assert_eq!(ov.sel - ov.scroll, viewport.rows - 2);
}

/// THE-3440: growing the terminal after opening notifications must let the
/// notification drill use the larger current screen cap.
#[test]
fn notification_drill_uses_resized_screen_clamp() {
    let long = format!("spawn failed: {} end-marker", "word ".repeat(200));
    let model = notif_model(
        vec![notif(NotificationKind::LogError, "pane", &long, 5)],
        vec![],
    );
    let mut ov = open_notifications_on(&model, 80, 12);
    assert_eq!(
        ov.handle_key_on_screen(
            &KeyCode::Enter,
            Modifiers::NONE,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        ),
        DetailOutcome::Pending
    );
    assert_eq!(ov.title(), "Notification");
    assert!(ov.rows > 9, "drill cap grows with the screen: {}", ov.rows);
    let viewport = ov
        .inner_rect(Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        })
        .unwrap();
    assert_eq!(
        viewport.rows, ov.rows,
        "viewport matches the current drill size"
    );
    assert!(ov.sel >= ov.scroll && ov.sel < ov.scroll + viewport.rows);
}

#[test]
fn wrap_full_text_keeps_every_word_and_breaks_long_tokens() {
    let lines = super::wrap_full_text("aaa bbb\nccc", 8);
    assert_eq!(lines, vec!["aaa bbb", "ccc"]);
    let long = "x".repeat(20);
    let wrapped = super::wrap_full_text(&long, 8);
    assert_eq!(wrapped.concat(), long);
    assert!(wrapped.iter().all(|l| l.len() <= 8));
}

// --- grouped overlay: folding, stale, filter ---------------------------

/// A blocked "agent needs input" worktree raised `age` seconds ago.
fn needs_input_at(model: &mut FrameModel, path: &str, age: i64) {
    use thegn_core::attention::{AttentionReason, AttentionScore, AttentionTier};
    model.sidebar_status.attention.insert(
        path.into(),
        AttentionScore {
            tier: AttentionTier::Blocked,
            sub: 0,
            reason: AttentionReason::AgentNeedsInput,
            since: Some(thegn_core::util::now() - age),
            episode: 0,
        },
    );
}

fn list_texts(ov: &DetailOverlay) -> Vec<String> {
    let DetailContent::List(l) = &ov.content else {
        panic!("expected a list");
    };
    l.rows.iter().map(|r| r.text.clone()).collect()
}

#[test]
fn same_batch_rows_fold_and_arrows_expand_and_collapse() {
    let mut model = FrameModel::default();
    for i in 0..3 {
        needs_input_at(&mut model, &format!("/wt/thegn/b313-the-{i}"), 60 + i);
    }
    let mut ov = open_notifications(&model);
    let members = |ov: &DetailOverlay| {
        list_texts(ov)
            .iter()
            .filter(|t| t.contains("agent needs input"))
            .count()
    };
    let t = list_texts(&ov);
    assert_eq!(t[0], "3 need input");
    assert_eq!(t[1], "Needs input (3)");
    assert_eq!(t[2], "Pipeline b313 \u{2014} 3 need input");
    assert_eq!(members(&ov), 0, "collapsed by default: {t:?}");
    // Right expands; the cursor stays on the group.
    assert_eq!(
        ov.handle_key(&KeyCode::RightArrow, Modifiers::NONE),
        DetailOutcome::Pending
    );
    assert_eq!(members(&ov), 3);
    // Left on a member collapses its group and lands on the group row.
    ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    assert_eq!(
        ov.handle_key(&KeyCode::LeftArrow, Modifiers::NONE),
        DetailOutcome::Pending
    );
    assert_eq!(members(&ov), 0);
    // Enter toggles it open again.
    ov.handle_key(&KeyCode::Enter, Modifiers::NONE);
    assert_eq!(members(&ov), 3);
}

#[test]
fn x_on_a_group_dismisses_every_member() {
    let mut model = FrameModel::default();
    for i in 0..2 {
        needs_input_at(&mut model, &format!("/wt/thegn/b313-the-{i}"), 60);
    }
    let mut ov = open_notifications(&model);
    let DetailOutcome::Act(DetailAction::DismissBatch { acks, keys, .. }) =
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE)
    else {
        panic!("x on a group is a batch dismissal");
    };
    assert_eq!(acks.len(), 2);
    assert!(
        DetailAction::DismissBatch {
            ids: vec![],
            acks: vec![],
            keys: keys.clone()
        }
        .keeps_overlay()
    );
    ov.remove_notif_leaves(&keys);
    assert_eq!(
        list_texts(&ov),
        vec!["Logs".to_string(), "open thegn.log".into()]
    );
}

#[test]
fn stale_rows_fold_into_older_and_do_not_count_on_the_badge() {
    let mut model = FrameModel::default();
    needs_input_at(&mut model, "/wt/thegn/b200-old", 3 * 24 * 3600);
    needs_input_at(&mut model, "/wt/thegn/b313-new", 60);
    assert_eq!(
        crate::handlers::attention::rollup(&model).count(),
        1,
        "only the live item counts"
    );
    let mut ov = open_notifications(&model);
    let t = list_texts(&ov);
    assert_eq!(t[0], "1 need input \u{b7} 1 older");
    let older = t
        .iter()
        .position(|x| x == "Older (1)")
        .expect("older group");
    let logs = t.iter().position(|x| x == "Logs").unwrap();
    assert!(older < logs && t[..older].iter().any(|x| x.contains("b313-new")));
    assert!(
        !t.iter().any(|x| x.contains("b200-old")),
        "collapsed: {t:?}"
    );
    // `D` dismisses exactly the stale item.
    let DetailOutcome::Act(DetailAction::DismissBatch { keys, .. }) =
        ov.handle_key(&KeyCode::Char('D'), Modifiers::NONE)
    else {
        panic!("D dismisses stale");
    };
    assert_eq!(keys, vec!["a:/wt/thegn/b200-old".to_string()]);
    ov.remove_notif_leaves(&keys);
    assert!(!list_texts(&ov).iter().any(|x| x.starts_with("Older")));
    // Nothing stale left: D does nothing.
    assert_eq!(
        ov.handle_key(&KeyCode::Char('D'), Modifiers::NONE),
        DetailOutcome::Pending
    );
}

#[test]
fn slash_filters_rows_and_escape_clears_before_closing() {
    let mut model = FrameModel::default();
    needs_input_at(&mut model, "/wt/thegn/b313-alpha", 60);
    needs_input_at(&mut model, "/wt/other/zzz", 70);
    let mut ov = open_notifications(&model);
    ov.handle_key(&KeyCode::Char('/'), Modifiers::NONE);
    for c in "zzz".chars() {
        assert_eq!(
            ov.handle_key(&KeyCode::Char(c), Modifiers::NONE),
            DetailOutcome::Pending
        );
    }
    // Typing is text, never an action (`x` would otherwise dismiss).
    assert_eq!(
        ov.handle_key(&KeyCode::Char('x'), Modifiers::NONE),
        DetailOutcome::Pending
    );
    ov.handle_key(&KeyCode::Backspace, Modifiers::NONE);
    let t = list_texts(&ov);
    assert!(t.iter().any(|x| x.contains("zzz")), "{t:?}");
    assert!(!t.iter().any(|x| x.contains("alpha")), "{t:?}");
    ov.handle_key(&KeyCode::Enter, Modifiers::NONE);
    // First Esc clears the filter, the next one closes.
    assert_eq!(
        ov.handle_key(&KeyCode::Escape, Modifiers::NONE),
        DetailOutcome::Pending
    );
    assert!(list_texts(&ov).iter().any(|x| x.contains("alpha")));
    assert_eq!(
        ov.handle_key(&KeyCode::Escape, Modifiers::NONE),
        DetailOutcome::Close
    );
}

#[test]
fn promoted_worktree_notification_stays_live_in_overlay_and_chip() {
    // The age-only host predicates put this promoted Info-default kind in
    // Older and omit it from the chip despite the hydrated Alert override.
    let now = thegn_core::util::now();
    let mut model = FrameModel::default();
    model
        .panel
        .notifications
        .push(thegn_core::notification::Notification {
            id: 7,
            kind: thegn_core::notification::NotificationKind::WorktreeCreated,
            source_ref: "worktree".into(),
            message: "promoted ready worktree".into(),
            created_at_ms: now - 90_000,
            read: false,
            worktree_path: String::new(),
        });
    model.panel.notification_priority.insert(
        "worktree_created",
        thegn_core::notification::Priority::Alert,
    );

    assert_eq!(crate::handlers::attention::rollup(&model).count(), 1);
    let texts = list_texts(&open_notifications(&model));
    assert!(
        texts
            .iter()
            .any(|text| text.contains("promoted ready worktree"))
    );
    assert!(
        !texts.iter().any(|text| text.starts_with("Older")),
        "{texts:?}"
    );
}

#[test]
fn grouped_overlay_renders_counts_groups_older_and_key_footer() {
    let mut model = FrameModel::default();
    for i in 0..3 {
        needs_input_at(&mut model, &format!("/wt/thegn/b313-the-{i}"), 60);
    }
    needs_input_at(&mut model, "/wt/thegn/b200-old", 3 * 24 * 3600);
    let ov = open_notifications(&model);
    let text = rendered_text(&ov, screen());
    for want in [
        "3 need input",
        "Needs input (3)",
        "Pipeline b313",
        "Older (1)",
        "x dismiss",
        "D stale",
        "/ filter",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
}

fn painted_text(s: &mut Surface) -> String {
    s.screen_cells()
        .iter()
        .map(|row| row.iter().map(|c| c.str().to_string()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn log_view_keeps_the_pinned_newest_line_visible_on_a_short_screen() {
    // Regression: the log drill asks for 18 rows, but the layer clamps the box
    // to the screen. The tail pin scrolled against the requested 17 body rows,
    // so on a short terminal the newest error — the line the drill exists to
    // show — was scrolled past the bottom of the drawn window.
    let lines: Vec<LogLine> = (0..30).map(|i| err_line(&format!("err-{i:02}"))).collect();
    let mut ov = list("Notifications", Vec::new(), "", 60, 10);
    ov.enter_log_view(lines);
    let short = Rect::full(100, 16);
    let mut s = Surface::new(short.cols, short.rows);
    ov.render(&mut s, short);
    let text = painted_text(&mut s);
    assert!(text.contains("err-29"), "newest line not drawn:\n{text}");
    // On a screen tall enough for the requested box nothing changes.
    let mut tall = Surface::new(120, 40);
    ov.render(&mut tall, screen());
    assert!(painted_text(&mut tall).contains("err-29"));
}

#[test]
fn actionable_list_cursor_stays_visible_when_the_box_is_clamped() {
    // The same mismatch for an actionable list opened unclamped (`list()` does
    // not fit to the screen): the `❯` row must be painted.
    let rows: Vec<DetailRow> = (0..20)
        .map(|i| {
            DetailRow::new(Tok::Slot(S::Text), "·", format!("row-{i:02}")).on_enter(
                DetailAction::OpenUrl(format!("https://example.invalid/{i}")),
            )
        })
        .collect();
    let mut ov = list("CI runs", rows, "", 60, 14);
    for _ in 0..13 {
        ov.handle_key(&KeyCode::DownArrow, Modifiers::NONE);
    }
    assert_eq!(ov.sel, 13);
    let short = Rect::full(100, 12);
    let mut s = Surface::new(short.cols, short.rows);
    ov.render(&mut s, short);
    let text = painted_text(&mut s);
    assert!(
        text.lines()
            .any(|l| l.contains('❯') && l.contains("row-13")),
        "cursor row not drawn:\n{text}"
    );
}

#[test]
fn wheel_scroll_keeps_actionable_list_cursor_with_the_painted_window() {
    let rows: Vec<DetailRow> = (0..30)
        .map(|i| {
            DetailRow::new(Tok::Slot(S::Text), "·", format!("run-{i:02}")).on_enter(
                DetailAction::OpenUrl(format!("https://example.invalid/{i}")),
            )
        })
        .collect();
    let mut ov = list("CI runs", rows, "", 60, 14);
    let screen = screen();
    assert_eq!(ov.handle_wheel(1, screen), DetailOutcome::Pending);
    assert_eq!(ov.scroll, 1);
    assert_eq!(ov.sel, 1);
    let mut surface = Surface::new(screen.cols, screen.rows);
    ov.render(&mut surface, screen);
    let text = painted_text(&mut surface);
    assert!(
        text.lines()
            .any(|line| line.contains('❯') && line.contains("run-01")),
        "wheel did not move the painted cursor:\n{text}"
    );
}

#[test]
fn wheel_scroll_unpins_log_cursor_from_the_tail() {
    let lines: Vec<LogLine> = (0..30).map(|i| err_line(&format!("err-{i:02}"))).collect();
    let mut ov = list("Notifications", Vec::new(), "", 60, 18);
    ov.enter_log_view(lines);
    let screen = screen();
    assert_eq!(ov.sel, 29);
    assert_eq!(ov.handle_wheel(-1, screen), DetailOutcome::Pending);
    assert_eq!(ov.sel, ov.scroll);
    assert!(matches!(&ov.content, DetailContent::Log(log) if !log.tail));
    let mut surface = Surface::new(screen.cols, screen.rows);
    ov.render(&mut surface, screen);
    let text = painted_text(&mut surface);
    assert!(text.contains("err-12"), "wheel-up row not drawn:\n{text}");
    assert!(
        !text.contains("err-29"),
        "tail pin overrode wheel-up:\n{text}"
    );
}

#[test]
fn keep_row_visible_follows_the_drawn_window() {
    assert_eq!(keep_row_visible(0, 5, 10), 0);
    assert_eq!(keep_row_visible(0, 12, 10), 3);
    assert_eq!(keep_row_visible(8, 3, 10), 3);
    assert_eq!(keep_row_visible(4, 7, 0), 4);
}
