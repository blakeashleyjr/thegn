use super::*;

const B: Budgets = Budgets {
    max_concurrent_lanes: 2,
    max_spawns_per_day: 12,
};

#[test]
fn admit_on_a_fresh_fixture_db_allows_every_kind() {
    let db = Db::open_memory().unwrap();
    for kind in [SpawnKind::NewLane, SpawnKind::NextStage, SpawnKind::Session] {
        assert_eq!(admit_at(&db, &B, 1_763_337_600_000, kind), Ok(()));
    }
}

#[test]
fn admit_fails_closed_when_the_usage_read_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("budget.sqlite");
    let db = Db::open_at(&path).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE automation_runs")
        .unwrap();
    for kind in [SpawnKind::NewLane, SpawnKind::NextStage, SpawnKind::Session] {
        let refusal = admit_at(&db, &B, 1_763_337_600_000, kind).unwrap_err();
        assert!(
            matches!(refusal, BudgetRefusal::Unreadable { .. }),
            "{refusal:?}"
        );
        assert!(refusal.to_string().contains("unreadable"), "{refusal}");
    }
}

#[test]
fn discount_own_row_removes_one_spawn_and_one_lane_for_a_new_lane() {
    let u = BudgetUsage {
        active_lanes: 2,
        all_lanes: 0,
        spawns_24h: 12,
    };
    assert_eq!(
        discount_own_row(u, SpawnKind::NewLane),
        BudgetUsage {
            active_lanes: 1,
            all_lanes: 0,
            spawns_24h: 11
        }
    );
    assert_eq!(
        discount_own_row(u, SpawnKind::Session),
        BudgetUsage {
            active_lanes: 2,
            all_lanes: 0,
            spawns_24h: 11
        }
    );
    assert_eq!(
        discount_own_row(BudgetUsage::default(), SpawnKind::NewLane),
        BudgetUsage::default()
    );
}

#[test]
fn with_pending_adds_saturating() {
    let u = BudgetUsage {
        active_lanes: 1,
        all_lanes: 0,
        spawns_24h: u32::MAX,
    };
    let p = BudgetUsage {
        active_lanes: 1,
        all_lanes: 0,
        spawns_24h: 1,
    };
    assert_eq!(
        with_pending(u, &p),
        BudgetUsage {
            active_lanes: 2,
            all_lanes: 0,
            spawns_24h: u32::MAX
        }
    );
}

#[test]
fn admit_planned_on_a_fresh_fixture_db_allows_every_kind() {
    let db = Db::open_memory().unwrap();
    for kind in [SpawnKind::NewLane, SpawnKind::NextStage, SpawnKind::Session] {
        assert_eq!(admit_planned_at(&db, &B, 1_763_337_600_000, kind), Ok(()));
    }
}

/// A `sessions.open` / `lead.wake` rule at `propose` still opens a
/// session (the executor ignores the ceiling for those caps), so its
/// runs must count as spawns; only a `pipeline.start` at `propose`
/// (which stores a proposal) is free.
#[test]
fn admit_planned_counts_session_spawns_at_propose() {
    use thegn_core::store::NewAutomationRun;
    let db = Db::open_memory().unwrap();
    let now_ms: i64 = 1_763_337_600_000;
    let now = now_ms / 1000;
    let run = |event: &str, cap: &str| NewAutomationRun {
        rule_id: "r".into(),
        event_id: event.into(),
        event_key: event.into(),
        trigger_kind: "notification".into(),
        event_summary: String::new(),
        action_cap: cap.into(),
        action_summary: String::new(),
        started_at: now - 60,
        autonomy: Some("propose".into()),
    };
    let earlier = db
        .start_automation_run(&run("earlier", "sessions.open"))
        .unwrap();
    db.finish_automation_run(earlier, "succeeded", None, None, now - 50)
        .unwrap();
    // A proposing pipeline.start spawns nothing and is not counted.
    let proposal = db
        .start_automation_run(&run("proposal", "pipeline.start"))
        .unwrap();
    db.finish_automation_run(proposal, "succeeded", None, None, now - 50)
        .unwrap();
    // The planned run's own started row.
    db.start_automation_run(&run("own", "lead.wake")).unwrap();
    let one_a_day = Budgets {
        max_concurrent_lanes: 2,
        max_spawns_per_day: 1,
    };
    assert_eq!(
        admit_planned_at(&db, &one_a_day, now_ms, SpawnKind::Session),
        Err(BudgetRefusal::SpawnsPerDay { limit: 1, used: 1 })
    );
    let two_a_day = Budgets {
        max_spawns_per_day: 2,
        ..one_a_day
    };
    assert_eq!(
        admit_planned_at(&db, &two_a_day, now_ms, SpawnKind::Session),
        Ok(())
    );
}

#[test]
fn decide_applies_the_core_policy_to_a_good_read() {
    let full = BudgetUsage {
        active_lanes: 2,
        all_lanes: 0,
        spawns_24h: 0,
    };
    assert_eq!(
        decide(&B, Ok(full), SpawnKind::NewLane),
        Err(BudgetRefusal::ConcurrentLanes {
            limit: 2,
            active: 2
        })
    );
    assert_eq!(decide(&B, Ok(full), SpawnKind::NextStage), Ok(()));
    assert!(matches!(
        decide(&B, Err(anyhow::anyhow!("locked")), SpawnKind::Session),
        Err(BudgetRefusal::Unreadable { .. })
    ));
}
