use super::*;
use crate::store::{
    MergeCandidate, MergeClaimRequest, MergeEnqueueIdentity, MergeEnqueueRegistry,
    MergeFinalOutcome, MergeFinalStatus,
};
use crate::store::{WorkspaceStore, WorktreeAuxStore};

const WORKTREE: &str = "/private/repo/feature";
const REPO: &str = "/private/repo";
const OID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OID_SHA256: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn candidate(oid: &str) -> MergeCandidate {
    MergeCandidate {
        branch_ref: "refs/heads/feature".into(),
        candidate_oid: oid.into(),
    }
}

fn enqueue_identity() -> MergeEnqueueIdentity {
    MergeEnqueueIdentity {
        common_dir: "/private/repo/.git".into(),
        common_dir_identity: "repo-inode".into(),
        admin_dir: "/private/repo/.git/worktrees/feature".into(),
        admin_dir_identity: "admin-inode".into(),
        worktree_root_identity: "root-inode".into(),
    }
}

fn bound(db: &Db, oid: &str) {
    db.enqueue_merge_candidate(WORKTREE, "feature", "main", &candidate(oid))
        .unwrap();
}

#[test]
fn enqueue_identity_round_trips_and_reenqueue_replaces_it() {
    let db = Db::open_memory().unwrap();
    let first = enqueue_identity();
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &first,
    )
    .unwrap();
    assert_eq!(db.merge_enqueue_identity(WORKTREE).unwrap(), Some(first));

    let replacement = MergeEnqueueIdentity {
        common_dir: "/private/other/.git".into(),
        common_dir_identity: "other-repo-inode".into(),
        admin_dir: "/private/other/.git/worktrees/feature".into(),
        admin_dir_identity: "other-admin-inode".into(),
        worktree_root_identity: "other-root-inode".into(),
    };
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_B),
        &replacement,
    )
    .unwrap();
    assert_eq!(
        db.merge_enqueue_identity(WORKTREE).unwrap(),
        Some(replacement)
    );
}

#[test]
fn queue_snapshot_keeps_held_row_with_identity_when_same_key_is_replaced() {
    let db = Db::open_memory().unwrap();
    let repo_b = MergeEnqueueIdentity {
        common_dir: "/private/repo-b/.git".into(),
        common_dir_identity: "repo-b-inode".into(),
        admin_dir: "/private/repo-b/.git/worktrees/feature".into(),
        admin_dir_identity: "repo-b-admin-inode".into(),
        worktree_root_identity: "repo-b-root-inode".into(),
    };
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "repo_b_branch",
        "main",
        &MergeCandidate {
            branch_ref: "refs/heads/repo_b_branch".into(),
            candidate_oid: OID_A.into(),
        },
        &repo_b,
    )
    .unwrap();
    db.conn()
        .execute(
            "UPDATE merge_queue SET status='landed', error_detail=?1 WHERE worktree=?2",
            rusqlite::params![
                crate::merge_sweep::CleanupHold::BranchRetained.marker(),
                WORKTREE
            ],
        )
        .unwrap();

    let snapshot = db
        .list_merge_queue_with_enqueue_identity()
        .unwrap()
        .remove(0);
    let repo_a = MergeEnqueueIdentity {
        common_dir: "/private/repo-a/.git".into(),
        common_dir_identity: "repo-a-inode".into(),
        admin_dir: "/private/repo-a/.git/worktrees/feature".into(),
        admin_dir_identity: "repo-a-admin-inode".into(),
        worktree_root_identity: "repo-a-root-inode".into(),
    };
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "repo_a_branch",
        "main",
        &MergeCandidate {
            branch_ref: "refs/heads/repo_a_branch".into(),
            candidate_oid: OID_B.into(),
        },
        &repo_a,
    )
    .unwrap();

    assert_eq!(snapshot.0.branch, "repo_b_branch");
    assert_eq!(
        snapshot.0.error_detail,
        Some(
            crate::merge_sweep::CleanupHold::BranchRetained
                .marker()
                .into()
        )
    );
    assert_eq!(snapshot.1, Some(repo_b));
    let replacement = db
        .list_merge_queue_with_enqueue_identity()
        .unwrap()
        .remove(0);
    assert_eq!(replacement.0.branch, "repo_a_branch");
    assert_eq!(replacement.1, Some(repo_a));
}

#[test]
fn enqueue_identity_is_cleared_by_unbound_and_identityless_enqueue() {
    let db = Db::open_memory().unwrap();
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &enqueue_identity(),
    )
    .unwrap();
    db.enqueue_merge(WORKTREE, "feature", "main").unwrap();
    assert_eq!(db.merge_enqueue_identity(WORKTREE).unwrap(), None);

    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &enqueue_identity(),
    )
    .unwrap();
    db.enqueue_merge_candidate(WORKTREE, "feature", "main", &candidate(OID_B))
        .unwrap();
    assert_eq!(db.merge_enqueue_identity(WORKTREE).unwrap(), None);
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_B))
    );

    db.put_worktree(
        "feature",
        REPO,
        WORKTREE,
        "feature",
        Some("remote-location"),
        None,
    )
    .unwrap();
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &enqueue_identity(),
    )
    .unwrap();
    assert!(
        db.enqueue_merge_if_worktree_matches(WORKTREE, "feature", REPO, "remote-location", "main")
            .unwrap()
    );
    assert_eq!(db.merge_enqueue_identity(WORKTREE).unwrap(), None);
    assert_eq!(db.merge_candidate(WORKTREE).unwrap(), None);
}

#[test]
fn enqueue_identity_rejects_empty_or_control_paths() {
    let db = Db::open_memory().unwrap();
    let identity = enqueue_identity();
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &identity,
    )
    .unwrap();
    for invalid in [
        MergeEnqueueIdentity {
            common_dir: String::new(),
            ..identity.clone()
        },
        MergeEnqueueIdentity {
            admin_dir: "/private/repo/.git/worktrees/feature\nother".into(),
            ..identity.clone()
        },
    ] {
        assert!(
            db.enqueue_merge_candidate_with_identity(
                WORKTREE,
                "feature",
                "main",
                &candidate(OID_B),
                &invalid,
            )
            .is_err()
        );
        assert_eq!(
            db.merge_enqueue_identity(WORKTREE).unwrap(),
            Some(identity.clone())
        );
        assert_eq!(
            db.merge_candidate(WORKTREE).unwrap(),
            Some(candidate(OID_A))
        );
    }
}

#[test]
fn enqueue_identity_claimed_row_is_refused() {
    let db = Db::open_memory().unwrap();
    let identity = enqueue_identity();
    db.put_worktree("feature", REPO, WORKTREE, "feature", None, None)
        .unwrap();
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &identity,
    )
    .unwrap();
    let claim = db
        .admit_merge_claim(&MergeClaimRequest {
            worktree: WORKTREE.into(),
            branch: "feature".into(),
            repo_root: REPO.into(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: crate::util::now_ms() + 60_000,
            owner_hint: Some("enqueue-identity-test".into()),
        })
        .unwrap()
        .unwrap();
    let claim_state_before = db
        .conn()
        .query_row(
            "SELECT claim_owner,claim_generation,claim_phase,claim_lease_until_ms,\
                    claim_owner_hint,claim_launch_nonce,claim_diagnostic,status \
             FROM merge_queue WHERE worktree=?1",
            [WORKTREE],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, String>(7)?,
                ))
            },
        )
        .unwrap();

    let error = db
        .enqueue_merge_candidate_with_identity(
            WORKTREE,
            "feature",
            "main",
            &candidate(OID_B),
            &MergeEnqueueIdentity {
                common_dir: "/private/other/.git".into(),
                common_dir_identity: "other-repo-inode".into(),
                admin_dir: "/private/other/.git/worktrees/feature".into(),
                admin_dir_identity: "other-admin-inode".into(),
                worktree_root_identity: "other-root-inode".into(),
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains(crate::store::MERGE_CLAIM_ACTIVE));
    assert_eq!(db.merge_enqueue_identity(WORKTREE).unwrap(), Some(identity));
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_A))
    );
    let claim_state_after = db
        .conn()
        .query_row(
            "SELECT claim_owner,claim_generation,claim_phase,claim_lease_until_ms,\
                    claim_owner_hint,claim_launch_nonce,claim_diagnostic,status \
             FROM merge_queue WHERE worktree=?1",
            [WORKTREE],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, String>(7)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(claim_state_after, claim_state_before);
    let settled = db.settle_merge_claim_no_child(&claim).unwrap();
    db.release_merge_claim(&settled).unwrap();
}

#[test]
fn bound_enqueue_records_ref_and_oid() {
    let db = Db::open_memory().unwrap();
    bound(&db, OID_A);
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_A))
    );
    bound(&db, OID_SHA256);
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_SHA256))
    );
}

#[test]
fn unbound_enqueue_clears_a_bound_pair() {
    let db = Db::open_memory().unwrap();
    bound(&db, OID_A);
    db.enqueue_merge(WORKTREE, "feature", "main").unwrap();
    assert_eq!(db.merge_candidate(WORKTREE).unwrap(), None);
}

#[test]
fn reenqueue_adopts_the_new_oid() {
    let db = Db::open_memory().unwrap();
    bound(&db, OID_A);
    bound(&db, OID_B);
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_B))
    );
}

#[test]
fn held_reenqueue_adopts_new_identity_and_resets_attempt_budget() {
    let db = Db::open_memory().unwrap();
    let original = enqueue_identity();
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &original,
    )
    .unwrap();
    db.replace_merge_status(
        WORKTREE,
        "needs_human",
        &crate::store::MergeStatusFields::default(),
    )
    .unwrap();
    db.set_merge_agent_attempts(WORKTREE, 4).unwrap();
    let refreshed = MergeEnqueueIdentity {
        worktree_root_identity: "recreated-root".into(),
        ..original.clone()
    };
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_B),
        &refreshed,
    )
    .unwrap();
    let mut rows = db.list_merge_queue().unwrap();
    let row = rows.remove(0);
    assert_eq!(row.status, "queued");
    assert_eq!(row.agent_attempts, 0);
    assert_eq!(
        db.merge_enqueue_identity(WORKTREE).unwrap(),
        Some(refreshed)
    );
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_B))
    );
}

#[test]
fn same_paths_and_candidate_do_not_hide_recreated_checkout_identity() {
    let db = Db::open_memory().unwrap();
    let original = enqueue_identity();
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &original,
    )
    .unwrap();
    let recreated = MergeEnqueueIdentity {
        worktree_root_identity: "new-root-inode".into(),
        common_dir_identity: "new-repository-inode".into(),
        admin_dir_identity: "new-admin-inode".into(),
        ..original.clone()
    };
    db.enqueue_merge_candidate_with_identity(
        WORKTREE,
        "feature",
        "main",
        &candidate(OID_A),
        &recreated,
    )
    .unwrap();
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_A))
    );
    assert_eq!(
        db.merge_enqueue_identity(WORKTREE).unwrap(),
        Some(recreated)
    );
}

#[test]
fn enqueue_with_registry_refuses_registry_replacement_before_write() {
    let db = Db::open_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO worktrees(worktree,branch,repo_path,location) VALUES(?1,'feature',?2,'local')",
            rusqlite::params![WORKTREE, REPO],
        )
        .unwrap();
    let observed = MergeEnqueueRegistry {
        branch: Some("feature".into()),
        repo_path: Some(REPO.into()),
        location: Some("local".into()),
    };
    db.conn()
        .execute(
            "UPDATE worktrees SET repo_path='/private/replaced' WHERE worktree=?1",
            [WORKTREE],
        )
        .unwrap();
    let error = db
        .enqueue_merge_candidate_with_registry(
            WORKTREE,
            "feature",
            "main",
            &candidate(OID_A),
            &enqueue_identity(),
            &observed,
        )
        .unwrap_err();
    assert!(error.to_string().contains("registry changed"));
    assert!(db.list_merge_queue().unwrap().is_empty());
}

#[test]
fn held_candidate_adoption_is_compare_and_swap_and_requires_folding() {
    let db = Db::open_memory().unwrap();
    bound(&db, OID_A);
    assert!(
        !db.adopt_merge_candidate(WORKTREE, &candidate(OID_A), OID_B)
            .unwrap()
    );
    db.replace_merge_status(
        WORKTREE,
        "folding",
        &crate::store::MergeStatusFields::default(),
    )
    .unwrap();
    assert!(
        db.adopt_merge_candidate(WORKTREE, &candidate(OID_A), OID_B)
            .unwrap()
    );
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_B))
    );
    assert!(
        !db.adopt_merge_candidate(WORKTREE, &candidate(OID_A), OID_B)
            .unwrap()
    );
}

#[test]
fn malformed_candidate_is_refused_and_writes_nothing() {
    let db = Db::open_memory().unwrap();
    let uppercase = format!("{}A", "a".repeat(39));
    let mut non_hex = OID_A.to_owned();
    non_hex.replace_range(..1, "g");
    for invalid in [
        MergeCandidate {
            branch_ref: "feature".into(),
            candidate_oid: OID_A.into(),
        },
        MergeCandidate {
            branch_ref: "refs/heads/feature".into(),
            candidate_oid: OID_A[..4].into(),
        },
        MergeCandidate {
            branch_ref: "refs/heads/feature".into(),
            candidate_oid: uppercase,
        },
        MergeCandidate {
            branch_ref: "refs/heads/feature".into(),
            candidate_oid: non_hex,
        },
    ] {
        assert!(
            db.enqueue_merge_candidate(WORKTREE, "feature", "main", &invalid)
                .is_err()
        );
        assert!(db.list_merge_queue().unwrap().is_empty());
        assert_eq!(db.merge_candidate(WORKTREE).unwrap(), None);
    }
}

#[test]
fn claimed_candidate_write_compares_claim_generation_and_old_candidate() {
    let db = Db::open_memory().unwrap();
    db.put_worktree("feature", REPO, WORKTREE, "feature", None, None)
        .unwrap();
    bound(&db, OID_A);
    let request = || MergeClaimRequest {
        worktree: WORKTREE.into(),
        branch: "feature".into(),
        repo_root: REPO.into(),
        target_branch: "main".into(),
        location: String::new(),
        expected_status: "queued".into(),
        lease_until_ms: crate::util::now_ms() + 60_000,
        owner_hint: Some("candidate-write-test".into()),
    };
    let stale = db.admit_merge_claim(&request()).unwrap().unwrap();
    let settled = db.settle_merge_claim_no_child(&stale).unwrap();
    db.release_merge_claim(&settled).unwrap();
    bound(&db, OID_B);
    let current = db.admit_merge_claim(&request()).unwrap().unwrap();
    let current = db
        .replace_merge_status_claimed(
            &current,
            "agent_running",
            &crate::store::MergeStatusFields::default(),
        )
        .unwrap();

    assert!(
        !db.record_merge_candidate_claimed(&stale, &candidate(OID_B), OID_B)
            .unwrap()
    );
    assert!(
        !db.record_merge_candidate_claimed(&current, &candidate(OID_A), OID_A)
            .unwrap()
    );
    assert!(
        db.record_merge_candidate_claimed(&current, &candidate(OID_B), OID_A)
            .unwrap()
    );
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_A))
    );

    // A late drain from the old generation cannot overwrite a re-enqueued pin.
    let current = db
        .replace_merge_status_claimed(
            &current,
            "agent_blocked",
            &crate::store::MergeStatusFields::default(),
        )
        .unwrap();
    let settled = db.settle_merge_claim_no_child(&current).unwrap();
    db.release_merge_claim(&settled).unwrap();
    db.retry_held_merge_entry(WORKTREE).unwrap();
    db.remove_merge_entry(WORKTREE).unwrap();
    bound(&db, OID_B);
    let replacement = db.admit_merge_claim(&request()).unwrap().unwrap();
    let replacement = db
        .replace_merge_status_claimed(
            &replacement,
            "agent_running",
            &crate::store::MergeStatusFields::default(),
        )
        .unwrap();
    assert!(
        !db.record_merge_candidate_claimed(&current, &candidate(OID_A), OID_B)
            .unwrap()
    );
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_B))
    );
    let settled = db.settle_merge_claim_no_child(&replacement).unwrap();
    db.release_merge_claim(&settled).unwrap();
}

#[test]
fn outcome_retry_and_claim_preserve_the_pair() {
    let db = Db::open_memory().unwrap();
    db.put_worktree("feature", REPO, WORKTREE, "feature", None, None)
        .unwrap();
    bound(&db, OID_A);
    let observed = db.observe_merge_outcome(WORKTREE).unwrap();
    assert_eq!(
        db.persist_merge_outcome(
            &observed,
            &MergeFinalOutcome {
                worktree: WORKTREE,
                branch: "feature",
                repo_root: REPO,
                target_branch: "main",
                location: "",
                status: MergeFinalStatus::Deferred,
                operation: crate::store::MergeOutcomeOperation::Integrate,
                result_oid: None,
                conflict_paths: None,
                error_detail: Some("retry me"),
                isolated: false,
                provenance: None,
            },
        )
        .unwrap(),
        crate::store::MergeOutcomeWrite::Written
    );
    assert_eq!(db.list_merge_queue().unwrap()[0].status, "deferred");
    assert_eq!(
        db.retry_held_merge_entry(WORKTREE).unwrap(),
        crate::store::MergeRetryOutcome::Rearmed
    );
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_A))
    );
    let claim = db
        .admit_merge_claim(&MergeClaimRequest {
            worktree: WORKTREE.into(),
            branch: "feature".into(),
            repo_root: REPO.into(),
            target_branch: "main".into(),
            location: String::new(),
            expected_status: "queued".into(),
            lease_until_ms: crate::util::now_ms() + 60_000,
            owner_hint: Some("candidate-test".into()),
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_A))
    );
    let settled = db.settle_merge_claim_no_child(&claim).unwrap();
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_A))
    );
    db.release_merge_claim(&settled).unwrap();
    assert_eq!(
        db.merge_candidate(WORKTREE).unwrap(),
        Some(candidate(OID_A))
    );
}

#[test]
fn remote_matched_enqueue_is_unbound() {
    let db = Db::open_memory().unwrap();
    db.put_worktree(
        "feature",
        REPO,
        WORKTREE,
        "feature",
        Some("remote-location"),
        None,
    )
    .unwrap();
    bound(&db, OID_A);
    assert!(
        db.enqueue_merge_if_worktree_matches(WORKTREE, "feature", REPO, "remote-location", "main")
            .unwrap()
    );
    assert_eq!(db.merge_candidate(WORKTREE).unwrap(), None);
}
