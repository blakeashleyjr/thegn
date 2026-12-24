use std::sync::{
    Arc, Barrier,
    atomic::{AtomicU64, Ordering},
};
use std::{sync::mpsc, time::Duration};

use thegn_jobs::{AttemptRecord, AttemptUsage, CommitOutcome, Queue, QueueError};

#[test]
fn sqlite_pool_loss_fences_old_worker_and_recovers_acknowledged_publication() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let now = Arc::new(AtomicU64::new(10));
    let mut queue = Queue::open_with_clock(&path, {
        let now = now.clone();
        move || now.load(Ordering::SeqCst)
    })
    .unwrap();
    queue.admit("run", "submit", "input-root", 1_000).unwrap();

    let lost = queue.claim("run", "pool-a", "worker-a", 10).unwrap();
    queue
        .record_usage(&lost, r#"{"cpuMs":7,"bytes":11}"#)
        .unwrap();
    now.store(20, Ordering::SeqCst);
    let selected = queue.claim("run", "pool-b", "worker-b", 30).unwrap();
    assert_eq!(selected.epoch, lost.epoch + 1);
    assert!(matches!(
        queue.publish(&lost, "old", "old-receipt", &[]),
        Err(QueueError::Fenced)
    ));
    queue
        .record_usage(&selected, r#"{"cpuMs":13,"bytes":29}"#)
        .unwrap();
    let outputs = vec![("report.json".to_owned(), "sha256:result".to_owned())];
    assert!(matches!(
        queue.publish(&selected, "manifest-v1", "receipt-1", &outputs),
        Ok(CommitOutcome::Published(receipt)) if receipt == "receipt-1"
    ));
    now.store(80, Ordering::SeqCst);
    drop(queue);

    let mut recovered = Queue::open_with_clock(&path, move || now.load(Ordering::SeqCst)).unwrap();
    assert!(matches!(
        recovered.publish(&selected, "manifest-v1", "receipt-1", &outputs),
        Ok(CommitOutcome::Replay(receipt)) if receipt == "receipt-1"
    ));
    assert_eq!(recovered.artifacts("run").unwrap(), outputs);
    assert_eq!(
        recovered.history("run").unwrap(),
        vec![
            AttemptRecord {
                run_id: "run".into(),
                epoch: lost.epoch,
                worker_id: "worker-a".into(),
                pool_id: "pool-a".into(),
                state: "expired".into()
            },
            AttemptRecord {
                run_id: "run".into(),
                epoch: selected.epoch,
                worker_id: "worker-b".into(),
                pool_id: "pool-b".into(),
                state: "committed".into()
            },
        ]
    );
    assert_eq!(
        recovered.usage("run").unwrap(),
        vec![
            AttemptUsage {
                run_id: "run".into(),
                epoch: lost.epoch,
                usage_json: r#"{"cpuMs":7,"bytes":11}"#.into()
            },
            AttemptUsage {
                run_id: "run".into(),
                epoch: selected.epoch,
                usage_json: r#"{"cpuMs":13,"bytes":29}"#.into()
            },
        ]
    );
}

#[test]
fn job_claim_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let mut setup = Queue::open_with_clock(&path, || 10).unwrap();
    setup.admit("run", "submit", "digest", 1_000).unwrap();
    drop(setup);

    let queue_a = Queue::open_with_clock(&path, || 10).unwrap();
    let queue_b = Queue::open_with_clock(&path, || 10).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let barrier_a = barrier.clone();
    let claim_a = std::thread::spawn(move || {
        let mut queue = queue_a;
        barrier_a.wait();
        let result = queue.claim("run", "pool-a", "worker-a", 100);
        (result, queue)
    });
    let barrier_b = barrier.clone();
    let claim_b = std::thread::spawn(move || {
        let mut queue = queue_b;
        barrier_b.wait();
        let result = queue.claim("run", "pool-b", "worker-b", 100);
        (result, queue)
    });
    let (result_a, queue_a) = claim_a.join().unwrap();
    let (result_b, queue_b) = claim_b.join().unwrap();

    assert_ne!(result_a.is_ok(), result_b.is_ok());
    assert!(result_a.is_ok() || result_b.is_ok());
    assert!(
        matches!(&result_a, Err(QueueError::Conflict))
            || matches!(&result_b, Err(QueueError::Conflict))
    );
    let history = queue_a.history("run").unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].epoch, 1);
    assert_eq!(queue_b.history("run").unwrap(), history);
}

#[test]
fn old_schema_migration_is_serialized_and_preserves_claimable_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    let legacy = rusqlite::Connection::open(&path).unwrap();
    legacy
        .execute_batch(
            "CREATE TABLE job_run(run_id TEXT PRIMARY KEY, submit_key TEXT NOT NULL UNIQUE,
                request_digest TEXT NOT NULL, state TEXT NOT NULL, epoch INTEGER NOT NULL DEFAULT 0,
                deadline_ms INTEGER NOT NULL);
             CREATE TABLE job_attempt(run_id TEXT NOT NULL REFERENCES job_run(run_id),
                epoch INTEGER NOT NULL, worker_id TEXT NOT NULL, pool_id TEXT NOT NULL, state TEXT NOT NULL,
                expires_ms INTEGER NOT NULL, usage_json TEXT, fingerprint TEXT, receipt TEXT,
                PRIMARY KEY(run_id,epoch));
             CREATE TABLE job_artifact(run_id TEXT NOT NULL, epoch INTEGER NOT NULL, name TEXT NOT NULL,
                digest TEXT NOT NULL, PRIMARY KEY(run_id,name),
                FOREIGN KEY(run_id,epoch) REFERENCES job_attempt(run_id,epoch));
             CREATE TABLE job_usage(run_id TEXT NOT NULL, epoch INTEGER NOT NULL, usage_json TEXT NOT NULL,
                PRIMARY KEY(run_id,epoch), FOREIGN KEY(run_id,epoch) REFERENCES job_attempt(run_id,epoch));
             INSERT INTO job_run(run_id,submit_key,request_digest,state,epoch,deadline_ms)
                VALUES('legacy-run','legacy-submit','digest','queued',0,1000);",
        )
        .unwrap();
    drop(legacy);

    let barrier = Arc::new(Barrier::new(2));
    let open = || {
        let path = path.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            barrier.wait();
            Queue::open_with_clock(path, || 10).map(|_| ()).is_ok()
        })
    };
    let opener_a = open();
    let opener_b = open();
    assert!(opener_a.join().unwrap());
    assert!(opener_b.join().unwrap());

    let mut migrated = Queue::open_with_clock(&path, || 10).unwrap();
    let attempt = migrated.claim("legacy-run", "pool", "worker", 100).unwrap();
    assert_eq!(attempt.epoch, 1);
    assert_eq!(migrated.history("legacy-run").unwrap().len(), 1);
}

#[test]
fn job_retry_backoff_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let now = Arc::new(AtomicU64::new(10));
    let clock = now.clone();
    let mut queue = Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();

    let first = queue.claim("run", "pool", "worker-a", 100).unwrap();
    queue.retry(&first, 50).unwrap();
    assert_eq!(queue.history("run").unwrap()[0].state, "failed");
    assert!(matches!(
        queue.claim("run", "pool", "worker-b", 100),
        Err(QueueError::Conflict)
    ));

    now.store(59, Ordering::SeqCst);
    assert!(matches!(
        queue.claim("run", "pool", "worker-b", 100),
        Err(QueueError::Conflict)
    ));
    now.store(60, Ordering::SeqCst);
    let second = queue.claim("run", "pool", "worker-b", 100).unwrap();
    assert_eq!(second.epoch, first.epoch + 1);
}

#[test]
fn retry_rechecks_expiry_after_waiting_for_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let now = Arc::new(AtomicU64::new(10));
    let clock = now.clone();
    let mut queue = Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = queue.claim("run", "pool", "worker", 20).unwrap();
    drop(queue);

    let (clock_tx, clock_rx) = mpsc::channel();
    let clock = now.clone();
    let retry_queue = Queue::open_with_clock(&path, move || {
        clock_tx.send(()).unwrap();
        clock.load(Ordering::SeqCst)
    })
    .unwrap();
    let mut lock_connection = rusqlite::Connection::open(&path).unwrap();
    let lock = lock_connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let retry = std::thread::spawn(move || {
        let mut queue = retry_queue;
        started_tx.send(()).unwrap();
        let result = queue.retry(&attempt, 50);
        (result, queue)
    });
    started_rx.recv().unwrap();
    let clock_called_while_locked = clock_rx.recv_timeout(Duration::from_millis(50)).is_ok();
    now.store(31, Ordering::SeqCst);
    lock.commit().unwrap();
    let (result, recovered) = retry.join().unwrap();

    assert!(!clock_called_while_locked);
    assert!(matches!(result, Err(QueueError::Fenced)));
    assert_eq!(
        recovered.history("run").unwrap(),
        vec![AttemptRecord {
            run_id: "run".into(),
            epoch: 1,
            worker_id: "worker".into(),
            pool_id: "pool".into(),
            state: "leased".into(),
        }]
    );
}

#[test]
fn publish_rechecks_expiry_after_waiting_for_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let now = Arc::new(AtomicU64::new(10));
    let mut setup = Queue::open_with_clock(&path, {
        let now = now.clone();
        move || now.load(Ordering::SeqCst)
    })
    .unwrap();
    setup.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = setup.claim("run", "pool", "worker", 20).unwrap();
    drop(setup);

    let (clock_tx, clock_rx) = mpsc::channel();
    let clock = now.clone();
    let publisher = Queue::open_with_clock(&path, move || {
        clock_tx.send(()).unwrap();
        clock.load(Ordering::SeqCst)
    })
    .unwrap();
    let mut lock_connection = rusqlite::Connection::open(&path).unwrap();
    let lock = lock_connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let publish = std::thread::spawn(move || {
        let mut queue = publisher;
        started_tx.send(()).unwrap();
        let result = queue.publish(&attempt, "fingerprint", "receipt", &[]);
        (result, queue)
    });
    started_rx.recv().unwrap();
    let clock_called_while_locked = clock_rx.recv_timeout(Duration::from_millis(50)).is_ok();
    now.store(31, Ordering::SeqCst);
    lock.commit().unwrap();
    let (result, recovered) = publish.join().unwrap();

    assert!(!clock_called_while_locked);
    assert!(matches!(result, Err(QueueError::Fenced)));
    assert_eq!(recovered.history("run").unwrap()[0].state, "leased");
    assert!(recovered.artifacts("run").unwrap().is_empty());
}

#[test]
fn publication_races_and_storage_failure_are_atomic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let mut setup = Queue::open_with_clock(&path, || 10).unwrap();
    setup.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = setup.claim("run", "pool", "worker", 100).unwrap();
    setup
        .admit("rollback", "rollback-submit", "digest", 1_000)
        .unwrap();
    let rollback_attempt = setup.claim("rollback", "pool", "worker", 100).unwrap();
    drop(setup);

    let mut first = Queue::open_with_clock(&path, || 10).unwrap();
    let mut second = Queue::open_with_clock(&path, || 10).unwrap();
    let barrier = Arc::new(Barrier::new(3));
    let barrier_a = barrier.clone();
    let attempt_a = attempt.clone();
    let publish_a = std::thread::spawn(move || {
        barrier_a.wait();
        first.publish(
            &attempt_a,
            "fingerprint",
            "receipt",
            &[("result.json".into(), "sha256:result".into())],
        )
    });
    let barrier_b = barrier.clone();
    let attempt_b = attempt.clone();
    let publish_b = std::thread::spawn(move || {
        barrier_b.wait();
        second.publish(
            &attempt_b,
            "fingerprint",
            "receipt",
            &[("result.json".into(), "sha256:result".into())],
        )
    });
    barrier.wait();
    let results = [publish_a.join().unwrap(), publish_b.join().unwrap()];
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Ok(CommitOutcome::Published(_))))
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Ok(CommitOutcome::Replay(_))))
            .count(),
        1
    );
    let recovered = Queue::open_with_clock(&path, || 10).unwrap();
    assert_eq!(
        recovered.artifacts("run").unwrap(),
        vec![("result.json".into(), "sha256:result".into())]
    );
    drop(recovered);

    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_artifact
             BEFORE INSERT ON job_artifact
             BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END;",
        )
        .unwrap();
    let mut queue = Queue::open_with_clock(&path, || 10).unwrap();
    assert!(matches!(
        queue.publish(
            &rollback_attempt,
            "rollback-fingerprint",
            "rollback-receipt",
            &[("broken.json".into(), "sha256:broken".into())]
        ),
        Err(QueueError::Sql(_))
    ));
    assert_eq!(queue.history("rollback").unwrap()[0].state, "leased");
    assert!(queue.artifacts("rollback").unwrap().is_empty());
    drop(queue);
    connection
        .execute_batch("DROP TRIGGER reject_artifact;")
        .unwrap();
    let mut recovered = Queue::open_with_clock(&path, || 10).unwrap();
    assert!(matches!(
        recovered.publish(
            &rollback_attempt,
            "rollback-fingerprint",
            "rollback-receipt",
            &[("broken.json".into(), "sha256:broken".into())]
        ),
        Ok(CommitOutcome::Published(_))
    ));
}

#[test]
fn cancellation_and_publication_have_one_jobs_authority_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let mut setup = Queue::open_with_clock(&path, || 10).unwrap();
    setup.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = setup.claim("run", "pool", "worker", 100).unwrap();
    drop(setup);

    let mut cancel_queue = Queue::open_with_clock(&path, || 10).unwrap();
    let mut publish_queue = Queue::open_with_clock(&path, || 10).unwrap();
    let barrier = Arc::new(Barrier::new(3));
    let cancel_barrier = barrier.clone();
    let cancel = std::thread::spawn(move || {
        cancel_barrier.wait();
        cancel_queue.cancel("run")
    });
    let publish_barrier = barrier.clone();
    let publish = std::thread::spawn(move || {
        publish_barrier.wait();
        publish_queue.publish(&attempt, "fingerprint", "receipt", &[])
    });
    barrier.wait();

    let cancelled = cancel.join().unwrap().is_ok();
    let published = matches!(publish.join().unwrap(), Ok(CommitOutcome::Published(_)));
    assert_ne!(cancelled, published);
    let recovered = Queue::open_with_clock(&path, || 10).unwrap();
    let state = recovered.history("run").unwrap()[0].state.clone();
    assert!(matches!(state.as_str(), "cancelled" | "committed"));
    // The winner decides the recorded state. The publish carries no artifacts,
    // so the artifact list stays empty either way.
    assert_eq!(state == "committed", published);
    assert!(recovered.artifacts("run").unwrap().is_empty());
}

#[test]
fn terminal_state_immutable() {
    for (run, terminal_state, attempt_state) in [
        ("completed", "complete", "committed"),
        ("cancelled", "cancelled", "cancelled"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let mut queue = Queue::open_with_clock(&path, || 10).unwrap();
        queue.admit(run, "submit", "digest", 1_000).unwrap();
        let attempt = queue.claim(run, "pool", "worker", 100).unwrap();
        if terminal_state == "complete" {
            queue
                .publish(&attempt, "fingerprint", "receipt", &[])
                .unwrap();
        } else {
            queue.cancel(run).unwrap();
        }
        drop(queue);

        let mut reopened = Queue::open_with_clock(&path, || 10).unwrap();
        assert!(matches!(
            reopened.claim(run, "pool", "other-worker", 100),
            Err(QueueError::Conflict)
        ));
        assert!(matches!(
            reopened.retry(&attempt, 0),
            Err(QueueError::Fenced)
        ));
        assert!(matches!(reopened.cancel(run), Err(QueueError::Conflict)));
        assert_eq!(reopened.history(run).unwrap()[0].state, attempt_state);
    }
}

#[test]
fn cancel_running_job() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let mut queue = Queue::open_with_clock(&path, || 10).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = queue.claim("run", "pool", "worker", 100).unwrap();

    queue.cancel("run").unwrap();
    assert_eq!(queue.history("run").unwrap()[0].state, "cancelled");
    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &[]),
        Err(QueueError::Fenced)
    ));
    assert!(matches!(
        queue.claim("run", "pool", "other-worker", 100),
        Err(QueueError::Conflict)
    ));
}

#[test]
fn jobs_persist_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let now = Arc::new(AtomicU64::new(10));
    let clock = now.clone();
    let mut queue = Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();
    let first = queue.claim("run", "pool", "worker-a", 100).unwrap();
    queue.retry(&first, 50).unwrap();
    drop(queue);

    let clock = now.clone();
    let mut reopened = Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
    assert_eq!(reopened.history("run").unwrap()[0].state, "failed");
    assert!(matches!(
        reopened.claim("run", "pool", "worker-b", 100),
        Err(QueueError::Conflict)
    ));
    now.store(60, Ordering::SeqCst);
    let second = reopened.claim("run", "pool", "worker-b", 100).unwrap();
    assert_eq!(second.epoch, first.epoch + 1);
}

#[test]
fn publish_rejects_duplicate_artifact_names_without_sql_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let mut queue = Queue::open_with_clock(&path, || 10).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = queue.claim("run", "pool", "worker", 100).unwrap();
    let duplicate = [
        ("out.tar".to_string(), "sha256:a".to_string()),
        ("out.tar".to_string(), "sha256:b".to_string()),
    ];

    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &duplicate),
        Err(QueueError::Invalid)
    ));
    // The rejected publish left nothing behind and the attempt is still live.
    assert!(queue.artifacts("run").unwrap().is_empty());
    assert_eq!(queue.history("run").unwrap()[0].state, "leased");
    let unique = [("out.tar".to_string(), "sha256:a".to_string())];
    assert_eq!(
        queue
            .publish(&attempt, "fingerprint", "receipt", &unique)
            .unwrap(),
        CommitOutcome::Published("receipt".into())
    );
}

#[test]
fn publish_replay_rejects_changed_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let mut queue = Queue::open_with_clock(&path, || 10).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = queue.claim("run", "pool", "worker", 100).unwrap();
    let original = vec![
        ("a.json".to_string(), "sha256:a".to_string()),
        ("b.json".to_string(), "sha256:b".to_string()),
    ];
    assert_eq!(
        queue
            .publish(&attempt, "fingerprint", "receipt", &original)
            .unwrap(),
        CommitOutcome::Published("receipt".into())
    );

    let changed = [
        ("a.json".to_string(), "sha256:a".to_string()),
        ("b.json".to_string(), "sha256:changed".to_string()),
    ];
    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &changed),
        Err(QueueError::Conflict)
    ));
    let extra = [
        ("a.json".to_string(), "sha256:a".to_string()),
        ("b.json".to_string(), "sha256:b".to_string()),
        ("c.json".to_string(), "sha256:c".to_string()),
    ];
    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &extra),
        Err(QueueError::Conflict)
    ));
    assert_eq!(queue.artifacts("run").unwrap(), original);

    let reordered = [original[1].clone(), original[0].clone()];
    assert_eq!(
        queue
            .publish(&attempt, "fingerprint", "receipt", &reordered)
            .unwrap(),
        CommitOutcome::Replay("receipt".into())
    );
}

#[test]
fn admit_replay_after_deadline_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let now = Arc::new(AtomicU64::new(10));
    let clock = now.clone();
    let mut queue = Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();
    now.store(2_000, Ordering::SeqCst);

    queue.admit("run", "submit", "digest", 1_000).unwrap();
    assert!(matches!(
        queue.admit("run", "submit", "other-digest", 1_000),
        Err(QueueError::Conflict)
    ));
    assert!(matches!(
        queue.admit("fresh", "fresh-submit", "digest", 1_000),
        Err(QueueError::Invalid)
    ));
}

#[test]
fn admit_reusing_run_id_under_new_key_is_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let mut queue = Queue::open_with_clock(dir.path().join("q.db"), || 10).unwrap();
    queue.admit("run", "key-1", "digest", 1_000).unwrap();
    assert!(matches!(
        queue.admit("run", "key-2", "digest", 1_000),
        Err(QueueError::Conflict)
    ));
}

#[cfg(unix)]
#[test]
fn sqlite_database_and_sidecars_are_owner_private() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    {
        let mut queue = Queue::open_with_clock(&path, || 10).unwrap();
        queue.admit("run", "submit", "digest", 1_000).unwrap();
        queue.claim("run", "pool", "worker", 100).unwrap();
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut queue = Queue::open_with_clock(&path, || 10).unwrap();
    queue.admit("run-2", "submit-2", "digest", 1_000).unwrap();
    for (label, file) in [
        ("database", path.clone()),
        ("wal", path.with_file_name("queue.db-wal")),
        ("shm", path.with_file_name("queue.db-shm")),
    ] {
        if file.exists() {
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{label} mode");
        }
    }
}

#[cfg(unix)]
#[test]
fn sqlite_open_refuses_symlinked_database_path() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.db");
    let link = dir.path().join("link.db");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    assert!(Queue::open_with_clock(&link, || 10).is_err());
    assert!(!target.exists());
}

#[test]
fn publish_rejects_escaping_artifact_names_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let mut queue = Queue::open_with_clock(dir.path().join("queue.db"), || 10).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = queue.claim("run", "pool", "worker", 100).unwrap();
    let bad_names = [
        "../escape",
        "/etc/passwd",
        "dir/../escape",
        "dir/./escape",
        "~/escape",
        "dir//escape",
        " dir/escape",
        "dir/escape ",
        "dir\\escape",
        "C:escape",
        "dir/\0escape",
    ];

    for name in bad_names {
        let artifacts = [(name.to_string(), "sha256:x".to_string())];
        assert!(
            matches!(
                queue.publish(&attempt, "fingerprint", "receipt", &artifacts),
                Err(QueueError::Invalid)
            ),
            "name={name:?}"
        );
        assert!(queue.artifacts("run").unwrap().is_empty());
        assert_eq!(queue.history("run").unwrap()[0].state, "leased");
    }

    let nested = [("reports/result.json".to_string(), "sha256:ok".to_string())];
    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &nested),
        Ok(CommitOutcome::Published(_))
    ));
}

#[test]
fn publish_replay_requires_identical_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let mut queue = Queue::open_with_clock(dir.path().join("queue.db"), || 10).unwrap();
    queue.admit("run", "submit", "digest", 1_000).unwrap();
    let attempt = queue.claim("run", "pool", "worker", 100).unwrap();
    let original = vec![
        ("a.txt".to_string(), "sha256:a".to_string()),
        ("b.txt".to_string(), "sha256:b".to_string()),
    ];
    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &original),
        Ok(CommitOutcome::Published(_))
    ));

    let reordered = vec![original[1].clone(), original[0].clone()];
    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &reordered),
        Ok(CommitOutcome::Replay(receipt)) if receipt == "receipt"
    ));

    let changed = vec![
        original[0].clone(),
        ("b.txt".to_string(), "sha256:other".to_string()),
    ];
    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &changed),
        Err(QueueError::Conflict)
    ));

    let missing = vec![original[0].clone()];
    assert!(matches!(
        queue.publish(&attempt, "fingerprint", "receipt", &missing),
        Err(QueueError::Conflict)
    ));
    assert_eq!(queue.artifacts("run").unwrap(), original);
}

fn clocked_queue(path: &std::path::Path, start: u64) -> (Queue, Arc<AtomicU64>) {
    let now = Arc::new(AtomicU64::new(start));
    let queue = Queue::open_with_clock(path, {
        let now = now.clone();
        move || now.load(Ordering::SeqCst)
    })
    .unwrap();
    (queue, now)
}

#[test]
fn renewed_lease_survives_past_its_original_ttl() {
    let dir = tempfile::tempdir().unwrap();
    let (mut queue, now) = clocked_queue(&dir.path().join("queue.db"), 0);
    queue.admit("run", "submit", "input-root", 1_000).unwrap();
    let a = queue.claim("run", "pool-a", "worker-a", 10).unwrap();

    now.store(8, Ordering::SeqCst);
    assert!(matches!(queue.renew(&a, 10), Ok(18)));
    now.store(16, Ordering::SeqCst);
    assert!(matches!(queue.renew(&a, 10), Ok(26)));

    now.store(20, Ordering::SeqCst);
    assert!(matches!(
        queue.claim("run", "pool-b", "worker-b", 10),
        Err(QueueError::Conflict)
    ));
    assert!(matches!(
        queue.publish(&a, "fp", "receipt", &[]),
        Ok(CommitOutcome::Published(receipt)) if receipt == "receipt"
    ));
}

#[test]
fn renew_is_fenced_and_clamped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut queue, now) = clocked_queue(&dir.path().join("queue.db"), 0);
    queue.admit("run", "submit", "input-root", 1_000).unwrap();
    let a = queue.claim("run", "pool-a", "worker-a", 10).unwrap();
    assert!(matches!(queue.renew(&a, 0), Err(QueueError::Invalid)));

    now.store(8, Ordering::SeqCst);
    assert!(matches!(queue.renew(&a, 10), Ok(18)));
    // A shorter ttl never shrinks the lease.
    assert!(matches!(queue.renew(&a, 1), Ok(18)));

    let mut other_pool = a.clone();
    other_pool.pool_id = "pool-b".into();
    assert!(matches!(
        queue.renew(&other_pool, 10),
        Err(QueueError::Fenced)
    ));
    let mut other_worker = a.clone();
    other_worker.worker_id = "worker-b".into();
    assert!(matches!(
        queue.renew(&other_worker, 10),
        Err(QueueError::Fenced)
    ));

    // Extend to just before the deadline, then clamp to the deadline.
    now.store(17, Ordering::SeqCst);
    assert!(matches!(queue.renew(&a, 978), Ok(995)));
    now.store(994, Ordering::SeqCst);
    assert!(matches!(queue.renew(&a, 100), Ok(1_000)));

    // The bound is strict: at the deadline the lease is gone.
    now.store(1_000, Ordering::SeqCst);
    assert!(matches!(queue.renew(&a, 10), Err(QueueError::Fenced)));
}

#[test]
fn replays_shared_reassignment_vector_through_queue() {
    let vector: serde_json::Value = serde_json::from_str(include_str!(
        "../../thegn-lease/tests/fixtures/reassignment.json"
    ))
    .unwrap();
    let deadline = vector["deadlineMs"].as_u64().unwrap();
    let ttl = vector["ttlMs"].as_u64().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (mut queue, now) = clocked_queue(&dir.path().join("queue.db"), 0);
    queue.admit("run", "submit", "digest", deadline).unwrap();
    let mut attempts = std::collections::BTreeMap::new();

    for operation in vector["operations"].as_array().unwrap() {
        let op = operation[0].as_str().unwrap();
        let worker = operation[1].as_str().unwrap().to_owned();
        let at = operation[2].as_u64().unwrap();
        let expected = operation[3].as_str().unwrap();
        now.store(at, Ordering::SeqCst);
        match op {
            "claim" => {
                let attempt = queue.claim("run", "pool", &worker, ttl).unwrap();
                assert_eq!(attempt.epoch, attempts.len() as u64 + 1);
                attempts.insert(worker, attempt);
                assert_eq!(expected, "leased");
            }
            "expire" => {
                // Queue expires lazily on the next claim; the row stays leased.
                let history = queue.history("run").unwrap();
                assert_eq!(history.last().unwrap().state, "leased");
                assert_eq!(expected, "ok");
            }
            "renew" => {
                let actual = match queue.renew(&attempts[&worker], ttl) {
                    Ok(_) => "ok",
                    Err(QueueError::Fenced) if expected == "expired" => "expired",
                    Err(QueueError::Fenced) => "fenced",
                    other => panic!("unexpected renew result: {other:?}"),
                };
                assert_eq!(actual, expected, "{op} from {worker} at {at}");
            }
            "commit" | "conflictingCommit" => {
                let fingerprint = if op == "conflictingCommit" {
                    "other"
                } else {
                    "report"
                };
                let actual = match queue.publish(&attempts[&worker], fingerprint, "receipt", &[]) {
                    Ok(CommitOutcome::Published(_)) => "publish",
                    Ok(CommitOutcome::Replay(_)) => "replay",
                    Err(QueueError::Fenced) if expected == "expired" => "expired",
                    Err(QueueError::Fenced) => "fenced",
                    Err(QueueError::Conflict) => "conflict",
                    other => panic!("unexpected commit result: {other:?}"),
                };
                assert_eq!(actual, expected, "{op} from {worker} at {at}");
            }
            _ => {}
        }
    }
}
