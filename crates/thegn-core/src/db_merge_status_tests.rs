use super::*;
use crate::store::WorkspaceStore;

const WORKTREE: &str = "/private/status-only";

fn seeded() -> Db {
    let db = Db::open_memory().unwrap();
    db.enqueue_merge(WORKTREE, "feature", "target").unwrap();
    db.set_merge_agent_attempts(WORKTREE, 2).unwrap();
    db.update_merge_status(
        WORKTREE,
        "deferred",
        Some("old-oid"),
        Some("old/path"),
        Some("old diagnostic"),
    )
    .unwrap();
    db
}

fn row(db: &Db) -> MergeQueueRow {
    let rows = db.list_merge_queue().unwrap();
    assert_eq!(rows.len(), 1);
    rows.into_iter().next().unwrap()
}

#[test]
fn gate_isolation_is_persisted_and_serialized_as_a_boolean() {
    let db = seeded();
    db.replace_merge_status(
        WORKTREE,
        "gate_failed",
        &MergeStatusFields {
            error_detail: Some("test failed".into()),
            isolated: true,
            ..Default::default()
        },
    )
    .unwrap();

    let saved = row(&db);
    assert!(saved.isolated);
    let json = serde_json::to_value(saved).unwrap();
    assert_eq!(json["isolated"], true);
}

#[test]
fn persisted_merge_error_details_are_redacted() {
    let db = seeded();
    let sentinel = "merge-db-secret-sentinel";
    let raw = format!(
        "gate rejected API_KEY={sentinel} https://user:{sentinel}@build-host-1.example/path"
    );
    db.update_merge_status(WORKTREE, "gate_error", None, None, Some(&raw))
        .unwrap();
    let saved = row(&db);
    let detail = saved.error_detail.expect("merge error detail was saved");
    assert!(detail.contains("gate rejected"), "{detail}");
    assert!(!detail.contains(sentinel), "{detail}");

    db.replace_merge_status(
        WORKTREE,
        "gate_error",
        &MergeStatusFields {
            error_detail: Some(raw),
            ..Default::default()
        },
    )
    .unwrap();
    let detail = row(&db)
        .error_detail
        .expect("replacement error detail was saved");
    assert!(detail.contains("gate rejected"), "{detail}");
    assert!(!detail.contains(sentinel), "{detail}");
}

#[test]
fn agent_blocked_status_rehydrates_with_its_hold_intact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.sqlite");
    {
        let db = Db::open_at(&path).unwrap();
        db.enqueue_merge(WORKTREE, "feature", "target").unwrap();
        db.set_merge_agent_attempts(WORKTREE, 2).unwrap();
        db.update_merge_status(
            WORKTREE,
            crate::attention::MqStatus::AgentBlocked.as_str(),
            None,
            None,
            Some("isolation policy unavailable"),
        )
        .unwrap();
    }

    let db = Db::open_at(&path).unwrap();
    let saved = row(&db);
    let status = crate::attention::MqStatus::parse(&saved.status).unwrap();
    assert_eq!(status, crate::attention::MqStatus::AgentBlocked);
    assert!(status.is_held());
    assert_eq!(saved.agent_attempts, 2);
    assert_eq!(
        saved.error_detail.as_deref(),
        Some("isolation policy unavailable")
    );
}

#[test]
fn retrying_agent_blocked_does_not_spend_an_attempt() {
    let db = seeded();
    db.set_merge_agent_attempts(WORKTREE, 2).unwrap();
    db.replace_merge_status(
        WORKTREE,
        crate::attention::MqStatus::AgentBlocked.as_str(),
        &MergeStatusFields {
            error_detail: Some("isolation policy unavailable".into()),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::Rearmed
    );
    let saved = row(&db);
    assert_eq!(saved.status, crate::attention::MqStatus::Queued.as_str());
    assert_eq!(saved.agent_attempts, 0);
}

#[test]
fn retry_held_rearms_only_held_statuses() {
    for status in crate::attention::MqStatus::ALL {
        let db = seeded();
        db.set_merge_agent_attempts(WORKTREE, 4).unwrap();
        db.replace_merge_status(
            WORKTREE,
            status.as_str(),
            &MergeStatusFields {
                result_oid: Some("result-oid".into()),
                conflict_paths: Some("conflict/path".into()),
                error_detail: Some("diagnostic".into()),
                isolated: false,
            },
        )
        .unwrap();
        let before = row(&db);
        let outcome = db.retry_held_merge_entry(WORKTREE).unwrap();
        if status.is_held() {
            assert_eq!(outcome, MergeRetryOutcome::Rearmed, "{status:?}");
            let after = row(&db);
            assert_eq!(after.status, "queued", "{status:?}");
            assert_eq!(after.agent_attempts, 0, "{status:?}");
            assert!(after.result_oid.is_none() && after.conflict_paths.is_none());
            assert!(after.error_detail.is_none());
        } else {
            assert_eq!(
                outcome,
                MergeRetryOutcome::NotRetryable {
                    status: status.as_str().into()
                },
                "{status:?}"
            );
            assert_eq!(row(&db), before, "{status:?}");
        }
    }
}

#[test]
fn retry_held_reports_missing_rows() {
    let db = Db::open_memory().unwrap();
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::NotQueued
    );
}

#[test]
fn retry_held_refuses_unknown_status_without_mutation() {
    let db = seeded();
    db.conn()
        .execute(
            "UPDATE merge_queue SET status='future_status' WHERE worktree=?1",
            [WORKTREE],
        )
        .unwrap();
    let before = row(&db);
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::NotRetryable {
            status: "future_status".into()
        }
    );
    assert_eq!(row(&db), before);
}

#[test]
fn retry_held_reports_claimed_rows() {
    let db = Db::open_memory().unwrap();
    db.put_worktree("feature", "/private/repo", WORKTREE, "feature", None, None)
        .unwrap();
    db.enqueue_merge(WORKTREE, "feature", "main").unwrap();
    let claim = db
        .admit_merge_claim(&MergeClaimRequest {
            worktree: WORKTREE.into(),
            branch: "feature".into(),
            repo_root: "/private/repo".into(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: crate::util::now_ms() + 60_000,
            owner_hint: Some("retry-test".into()),
        })
        .unwrap();
    assert!(claim.is_some());
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::Claimed
    );
}

#[test]
fn exact_replacement_clears_stale_columns_without_renominating() {
    for status in [
        "folding",
        "ready",
        "landed",
        "deferred",
        "gate_failed",
        "gate_error",
        "needs_human",
        "agent_running",
        "agent_blocked",
    ] {
        let db = seeded();
        let before = row(&db);
        let fields = MergeStatusFields {
            result_oid: matches!(status, "ready" | "landed").then(|| "full-result-oid".into()),
            conflict_paths: None,
            error_detail: (status != "folding").then(|| "new diagnostic".into()),
            isolated: false,
        };
        db.replace_merge_status(WORKTREE, status, &fields).unwrap();
        let after = row(&db);
        assert_eq!(after.status, status);
        assert_eq!(after.result_oid, fields.result_oid);
        assert_eq!(after.conflict_paths, fields.conflict_paths);
        assert_eq!(after.error_detail, fields.error_detail);
        assert_eq!(after.worktree, before.worktree);
        assert_eq!(after.branch, before.branch);
        assert_eq!(after.target_branch, before.target_branch);
        assert_eq!(after.location, before.location);
        assert_eq!(after.agent_attempts, before.agent_attempts);
        assert_eq!(after.queued_at, before.queued_at);
    }
}

#[test]
fn conflict_retry_then_gate_error_has_only_current_error_detail() {
    let db = seeded();
    db.replace_merge_status(
        WORKTREE,
        "deferred",
        &MergeStatusFields {
            conflict_paths: Some("src/a.rs\nmodules/lib".into()),
            error_detail: Some("submodule pointer context".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        crate::store::MergeRetryOutcome::Rearmed
    );
    let retry = row(&db);
    assert_eq!(retry.status, "queued");
    assert_eq!(retry.agent_attempts, 0);
    assert!(
        retry.result_oid.is_none()
            && retry.conflict_paths.is_none()
            && retry.error_detail.is_none()
    );
    db.replace_merge_status(
        WORKTREE,
        "gate_error",
        &MergeStatusFields {
            error_detail: Some("gate binary unavailable".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let held = row(&db);
    assert_eq!(held.status, "gate_error");
    assert!(held.result_oid.is_none() && held.conflict_paths.is_none());
    assert_eq!(
        held.error_detail.as_deref(),
        Some("gate binary unavailable")
    );
    assert_eq!(held.agent_attempts, 0);
}

#[test]
fn null_clears_but_empty_string_remains_a_value_and_legacy_none_preserves() {
    let db = seeded();
    db.replace_merge_status(
        WORKTREE,
        "deferred",
        &MergeStatusFields {
            error_detail: Some(String::new()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(row(&db).error_detail.as_deref(), Some(""));
    db.update_merge_status(WORKTREE, "folding", None, None, None)
        .unwrap();
    assert_eq!(row(&db).error_detail.as_deref(), Some(""));
    db.replace_merge_status(WORKTREE, "folding", &MergeStatusFields::default())
        .unwrap();
    assert!(row(&db).error_detail.is_none());
}

#[test]
fn missing_row_and_sql_failure_are_visible_without_other_row_changes() {
    let db = seeded();
    let before = row(&db);
    assert!(
        db.replace_merge_status("/missing", "landed", &MergeStatusFields::default())
            .is_err()
    );
    assert_eq!(row(&db), before);
    db.conn()
        .execute_batch(
            "CREATE TRIGGER refuse_status BEFORE UPDATE ON merge_queue
        BEGIN SELECT RAISE(ABORT,'private fixture refusal'); END;",
        )
        .unwrap();
    assert!(
        db.replace_merge_status(WORKTREE, "landed", &MergeStatusFields::default())
            .is_err()
    );
    assert_eq!(row(&db), before);
    assert!(
        db.replace_merge_status(
            WORKTREE,
            "landed",
            &MergeStatusFields {
                result_oid: Some(String::new()),
                ..Default::default()
            },
        )
        .is_err()
    );
    assert_eq!(row(&db), before);
}

#[test]
fn landed_status_requires_an_effective_nonempty_result_oid() {
    let db = seeded();
    let before = row(&db);

    assert!(
        db.replace_merge_status(WORKTREE, "landed", &MergeStatusFields::default())
            .is_err()
    );
    assert_eq!(row(&db), before);

    // The legacy COALESCE form may re-stamp a landed row while preserving its
    // existing identity, but it cannot create or overwrite one with empty text.
    db.update_merge_status(WORKTREE, "landed", None, None, None)
        .unwrap();
    assert_eq!(row(&db).result_oid.as_deref(), Some("old-oid"));
    let before_empty = row(&db);
    assert!(
        db.update_merge_status(WORKTREE, "landed", Some(""), None, None)
            .is_err()
    );
    assert_eq!(row(&db), before_empty);

    db.replace_merge_status(
        WORKTREE,
        "deferred",
        &MergeStatusFields {
            result_oid: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        db.update_merge_status(WORKTREE, "landed", None, None, None)
            .is_err()
    );
    assert_eq!(row(&db).status, "deferred");
}

#[test]
fn landed_identity_backfill_is_exact_and_rejects_stale_rows() {
    let db = seeded();
    // Simulate the pre-THE-687 rows that the guarded writers can no longer
    // create; the sweep's repair seam must still be able to recover them.
    db.conn()
        .execute(
            "UPDATE merge_queue SET status='landed', result_oid=NULL",
            [],
        )
        .unwrap();
    let expected = row(&db);
    assert!(
        db.backfill_landed_result_oid(&expected, "derived-oid")
            .unwrap()
    );
    assert_eq!(row(&db).result_oid.as_deref(), Some("derived-oid"));

    db.conn()
        .execute("UPDATE merge_queue SET result_oid=NULL", [])
        .unwrap();
    db.update_merge_status(WORKTREE, "deferred", None, None, None)
        .unwrap();
    assert!(
        !db.backfill_landed_result_oid(&expected, "derived-again")
            .unwrap()
    );
    assert_eq!(row(&db).status, "deferred");
}

#[test]
fn landed_identity_backfill_repairs_empty_legacy_values() {
    let db = seeded();
    db.conn()
        .execute("UPDATE merge_queue SET status='landed', result_oid=''", [])
        .unwrap();
    let expected = row(&db);
    assert!(
        db.backfill_landed_result_oid(&expected, "derived-empty-oid")
            .unwrap()
    );
    assert_eq!(row(&db).result_oid.as_deref(), Some("derived-empty-oid"));
}

#[test]
fn landed_identity_backfill_does_not_advance_the_grace_period_clock() {
    // merge_sweep's merged-worktree grace period reads `updated_at` as the
    // landed timestamp (see `merge_sweep::landed_at`). A backfill that fills
    // in a missing `result_oid` must not also re-stamp `updated_at`, or a
    // worktree already past its TTL gets its grace period reset (THE-693).
    let db = seeded();
    db.conn()
        .execute(
            "UPDATE merge_queue SET status='landed', result_oid=NULL, updated_at=100",
            [],
        )
        .unwrap();
    let expected = row(&db);
    assert_eq!(expected.updated_at, 100);

    assert!(
        db.backfill_landed_result_oid(&expected, "derived-oid")
            .unwrap()
    );

    let after = row(&db);
    assert_eq!(after.result_oid.as_deref(), Some("derived-oid"));
    assert_eq!(
        after.updated_at, 100,
        "backfill must not advance the merge-sweep grace-period clock"
    );
}

fn assert_fresh_row(r: &MergeQueueRow) {
    assert_eq!(r.status, "queued");
    assert_eq!(r.agent_attempts, 0, "re-enqueue must refill the budget");
    assert_eq!(r.result_oid, None);
    assert_eq!(r.conflict_paths, None);
    assert_eq!(r.error_detail, None);
}

#[test]
fn local_re_enqueue_resets_attempt_budget_and_prior_detail() {
    let db = seeded();
    assert_eq!(row(&db).agent_attempts, 2);
    db.enqueue_merge(WORKTREE, "feature", "target").unwrap();
    assert_fresh_row(&row(&db));
}

#[test]
fn remote_re_enqueue_resets_attempt_budget_and_prior_detail() {
    let db = Db::open_memory().unwrap();
    db.put_worktree(
        "repo-f",
        "/repos/p",
        WORKTREE,
        "feature",
        Some("loc-v1"),
        None,
    )
    .unwrap();
    db.enqueue_merge(WORKTREE, "feature", "target").unwrap();
    db.set_merge_agent_attempts(WORKTREE, 3).unwrap();
    db.update_merge_status(WORKTREE, "needs_human", Some("o"), Some("p"), Some("e"))
        .unwrap();
    assert!(
        db.enqueue_merge_if_worktree_matches(WORKTREE, "feature", "/repos/p", "loc-v1", "target")
            .unwrap()
    );
    assert_fresh_row(&row(&db));
}

#[test]
fn re_enqueue_keeps_budget_of_an_active_row_and_resets_finished_rows() {
    for status in ["queued", "folding", "verifying", "agent_running"] {
        let db = seeded();
        db.update_merge_status(WORKTREE, status, None, None, None)
            .unwrap();
        db.enqueue_merge(WORKTREE, "feature", "target").unwrap();
        let r = row(&db);
        assert_eq!(r.status, "queued");
        assert_eq!(r.agent_attempts, 2, "active {status} keeps its budget");
    }
    for status in [
        "deferred",
        "gate_failed",
        "gate_error",
        "needs_human",
        "ready",
        "landed",
    ] {
        let db = seeded();
        db.update_merge_status(WORKTREE, status, Some("o"), Some("p"), Some("e"))
            .unwrap();
        db.enqueue_merge(WORKTREE, "feature", "target").unwrap();
        assert_fresh_row(&row(&db));
    }
}

#[test]
fn unknown_status_writes_are_refused_without_mutation() {
    let db = seeded();
    let before = row(&db);
    let error = db
        .update_merge_status(WORKTREE, "bogus", None, None, None)
        .unwrap_err();
    assert!(error.to_string().contains("unknown merge-queue status"));
    assert_eq!(row(&db), before);

    let error = db
        .replace_merge_status(WORKTREE, "bogus", &MergeStatusFields::default())
        .unwrap_err();
    assert!(error.to_string().contains("unknown merge-queue status"));
    assert_eq!(row(&db), before);

    let claimed_db = Db::open_memory().unwrap();
    claimed_db
        .put_worktree("feature", "/private/repo", WORKTREE, "feature", None, None)
        .unwrap();
    claimed_db
        .enqueue_merge(WORKTREE, "feature", "main")
        .unwrap();
    let claim = claimed_db
        .admit_merge_claim(&MergeClaimRequest {
            worktree: WORKTREE.into(),
            branch: "feature".into(),
            repo_root: "/private/repo".into(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: crate::util::now_ms() + 60_000,
            owner_hint: Some("unknown-status-test".into()),
        })
        .unwrap()
        .unwrap();
    let claim = claimed_db.settle_merge_claim_no_child(&claim).unwrap();
    let before = row(&claimed_db);
    let error = claimed_db
        .replace_merge_status_claimed(&claim, "bogus", &MergeStatusFields::default())
        .unwrap_err();
    assert!(error.to_string().contains("unknown merge-queue status"));
    assert_eq!(row(&claimed_db), before);
}

#[test]
fn every_canonical_status_is_writable() {
    for status in crate::attention::MqStatus::ALL {
        let db = seeded();
        db.update_merge_status(WORKTREE, status.as_str(), Some("oid"), None, None)
            .unwrap();
        assert_eq!(row(&db).status, status.as_str(), "{status:?}");
    }
}

#[test]
fn operator_table_matches_the_database_cell_by_cell() {
    use crate::attention::{MqOperation, MqStatus, MqTransition};

    for operation in MqOperation::ALL {
        for status in MqStatus::ALL {
            for claimed in [false, true] {
                let db = seeded();
                let fields = MergeStatusFields {
                    result_oid: (status == MqStatus::Landed).then(|| "result-oid".into()),
                    ..Default::default()
                };
                db.replace_merge_status(WORKTREE, status.as_str(), &fields)
                    .unwrap();
                db.conn()
                    .execute(
                        "UPDATE merge_queue SET candidate_oid='candidate-oid' WHERE worktree=?1",
                        [WORKTREE],
                    )
                    .unwrap();
                if claimed {
                    db.conn()
                        .execute(
                            "UPDATE merge_queue SET claim_owner='other-drain' WHERE worktree=?1",
                            [WORKTREE],
                        )
                        .unwrap();
                }
                let before = row(&db);
                let cell = format!("{} / {status:?} / claimed={claimed}", operation.as_str());
                match (operation.transition(status, claimed), operation) {
                    (MqTransition::Requeue, MqOperation::Retry) => {
                        assert_eq!(
                            db.retry_held_merge_entry(WORKTREE).unwrap(),
                            MergeRetryOutcome::Rearmed,
                            "{cell}"
                        );
                        assert_eq!(row(&db).status, "queued", "{cell}");
                    }
                    (MqTransition::Delete, MqOperation::Remove | MqOperation::Clear) => {
                        db.remove_merge_entry(WORKTREE).unwrap();
                        assert!(db.list_merge_queue().unwrap().is_empty(), "{cell}");
                    }
                    (MqTransition::Refuse, MqOperation::Retry) => {
                        let outcome = db.retry_held_merge_entry(WORKTREE).unwrap();
                        assert!(
                            matches!(
                                outcome,
                                MergeRetryOutcome::Claimed | MergeRetryOutcome::NotRetryable { .. }
                            ),
                            "{cell}: {outcome:?}"
                        );
                        assert_eq!(row(&db), before, "{cell}");
                    }
                    (MqTransition::Refuse, MqOperation::Remove | MqOperation::Clear) => {
                        let result = db.remove_merge_entry(WORKTREE);
                        assert_eq!(
                            result.unwrap_err().to_string(),
                            crate::store::MERGE_CLAIM_ACTIVE,
                            "{cell}"
                        );
                        assert_eq!(row(&db), before, "{cell}");
                    }
                    (transition, operation) => {
                        panic!("unexpected table cell {operation:?} / {status:?}: {transition:?}");
                    }
                }
                let events = db.merge_queue_events(WORKTREE, 10).unwrap();
                assert_eq!(events.len(), 1, "{cell}: {events:?}");
                let event = &events[0];
                let (expected_operation, expected_outcome, expected_new_status) =
                    match operation.transition(status, claimed) {
                        MqTransition::Requeue => ("retry", "rearmed", Some("queued")),
                        MqTransition::Delete => ("remove", "deleted", None),
                        MqTransition::Refuse if claimed => (
                            if operation == MqOperation::Retry {
                                "retry"
                            } else {
                                "remove"
                            },
                            "claimed",
                            None,
                        ),
                        MqTransition::Refuse => ("retry", "not_retryable", None),
                    };
                assert_eq!(event.operation, expected_operation, "{cell}");
                assert_eq!(event.outcome, expected_outcome, "{cell}");
                assert_eq!(event.old_status, status.as_str(), "{cell}");
                assert_eq!(event.new_status.as_deref(), expected_new_status, "{cell}");
                assert_eq!(event.row_updated_at, before.updated_at, "{cell}");
                assert_eq!(
                    event.candidate_oid.as_deref(),
                    Some("candidate-oid"),
                    "{cell}"
                );
                assert_eq!(event.result_oid, before.result_oid, "{cell}");
                assert_eq!(
                    event.actor,
                    format!("thegn pid {}", std::process::id()),
                    "{cell}"
                );
            }
        }
    }
}

#[test]
fn merge_queue_events_are_bounded_per_worktree() {
    let db = seeded();
    for _ in 0..204 {
        assert_eq!(
            db.retry_held_merge_entry(WORKTREE).unwrap(),
            MergeRetryOutcome::Rearmed
        );
        db.replace_merge_status(WORKTREE, "deferred", &MergeStatusFields::default())
            .unwrap();
    }
    db.replace_merge_status(WORKTREE, "queued", &MergeStatusFields::default())
        .unwrap();
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::NotRetryable {
            status: "queued".into()
        }
    );
    let events = db
        .merge_queue_events(WORKTREE, crate::store::MERGE_QUEUE_EVENTS_PER_WORKTREE + 1)
        .unwrap();
    assert_eq!(events.len(), crate::store::MERGE_QUEUE_EVENTS_PER_WORKTREE);
    assert_eq!(events[0].outcome, "not_retryable");
    assert_eq!(events[1].outcome, "rearmed");
    assert_eq!(events[1].new_status.as_deref(), Some("queued"));
    assert!(events.iter().all(|event| event.worktree == WORKTREE));
}

#[test]
fn remove_inside_a_caller_transaction_records_one_event() {
    let db = seeded();

    let removed = db.transaction(|db| db.remove_merge_entry(WORKTREE));

    assert!(removed.is_ok());
    assert!(db.list_merge_queue().unwrap().is_empty());
    let events = db.merge_queue_events(WORKTREE, 10).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, "deleted");

    let retry_db = seeded();
    let retried = retry_db.transaction(|db| db.retry_held_merge_entry(WORKTREE));
    assert_eq!(retried.unwrap(), MergeRetryOutcome::Rearmed);
    assert_eq!(row(&retry_db).status, "queued");
    let retry_events = retry_db.merge_queue_events(WORKTREE, 10).unwrap();
    assert_eq!(retry_events.len(), 1);
    assert_eq!(retry_events[0].outcome, "rearmed");
}

#[test]
fn retry_and_remove_of_a_missing_row_record_nothing() {
    let db = Db::open_memory().unwrap();
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::NotQueued
    );
    db.remove_merge_entry(WORKTREE).unwrap();
    assert!(db.merge_queue_events(WORKTREE, 10).unwrap().is_empty());
}

#[test]
fn del_worktree_retires_the_events_of_an_unclaimed_row() {
    let db = seeded();
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::Rearmed
    );

    db.del_worktree(WORKTREE).unwrap();

    assert!(db.list_merge_queue().unwrap().is_empty());
    assert!(db.merge_queue_events(WORKTREE, 10).unwrap().is_empty());
}

#[test]
fn del_worktree_keeps_events_while_a_drain_holds_the_row() {
    let db = seeded();
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::Rearmed
    );
    db.conn()
        .execute(
            "UPDATE merge_queue SET claim_owner='other-drain', claim_phase='claimed_no_child', \
             claim_lease_until_ms=?2 WHERE worktree=?1",
            params![WORKTREE, crate::util::now_ms() + 60_000],
        )
        .unwrap();

    db.del_worktree(WORKTREE).unwrap();

    assert_eq!(db.list_merge_queue().unwrap().len(), 1);
    assert_eq!(db.merge_queue_events(WORKTREE, 10).unwrap().len(), 1);
}

#[test]
fn del_worktree_retires_events_of_a_removed_row() {
    let db = seeded();
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::Rearmed
    );
    db.remove_merge_entry(WORKTREE).unwrap();
    assert_eq!(db.merge_queue_events(WORKTREE, 10).unwrap().len(), 2);

    db.del_worktree(WORKTREE).unwrap();

    assert!(db.merge_queue_events(WORKTREE, 10).unwrap().is_empty());
}

#[test]
fn rename_retires_old_path_events_only_without_a_queue_row() {
    let removed = seeded();
    assert_eq!(
        removed.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::Rearmed
    );
    removed.remove_merge_entry(WORKTREE).unwrap();
    removed
        .rename_worktree(
            WORKTREE,
            "/private/status-renamed",
            "app/renamed",
            "renamed",
        )
        .unwrap();
    assert!(removed.merge_queue_events(WORKTREE, 10).unwrap().is_empty());

    let queued = seeded();
    assert_eq!(
        queued.retry_held_merge_entry(WORKTREE).unwrap(),
        MergeRetryOutcome::Rearmed
    );
    queued
        .rename_worktree(
            WORKTREE,
            "/private/status-renamed",
            "app/renamed",
            "renamed",
        )
        .unwrap();
    assert_eq!(queued.merge_queue_events(WORKTREE, 10).unwrap().len(), 1);
}

#[test]
fn rename_rolls_back_registry_update_when_event_retirement_fails() {
    let db = seeded();
    db.remove_merge_entry(WORKTREE).unwrap();
    db.conn()
        .execute(
            "INSERT INTO worktrees(worktree,location) VALUES(?1,'local')",
            [WORKTREE],
        )
        .unwrap();
    db.conn()
        .execute_batch(
            "CREATE TRIGGER reject_merge_event_retirement
             BEFORE DELETE ON merge_queue_events
             BEGIN
                 SELECT RAISE(ABORT, 'event retirement failed');
             END;",
        )
        .unwrap();

    assert!(
        db.rename_worktree(
            WORKTREE,
            "/private/status-renamed",
            "app/renamed",
            "renamed",
        )
        .is_err()
    );

    let old_rows: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM worktrees WHERE worktree=?1",
            [WORKTREE],
            |row| row.get(0),
        )
        .unwrap();
    let new_rows: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM worktrees WHERE worktree='/private/status-renamed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        old_rows, 1,
        "failed event retirement must roll back the rekey"
    );
    assert_eq!(
        new_rows, 0,
        "failed event retirement must leave no new registry row"
    );
}
