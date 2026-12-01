use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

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
