use std::{
    fs,
    sync::{Arc, Barrier},
    thread,
};

use thegn_cas::ObjectStore;

fn store() -> (tempfile::TempDir, ObjectStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = ObjectStore::open(dir.path()).unwrap();
    (dir, store)
}

#[test]
fn cas_dedupes_identical() {
    let (dir, store) = store();
    let first = store.put(b"same bytes").unwrap();
    let second = store.put(b"same bytes").unwrap();

    assert_eq!(first, second);
    assert_eq!(store.read(&first).unwrap(), b"same bytes");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn cas_detects_corruption() {
    let (dir, store) = store();
    let digest = store.put(b"original").unwrap();
    fs::write(dir.path().join(digest.hash()), b"corrupt!").unwrap();

    assert!(store.read(&digest).is_err());
}

#[test]
fn cas_concurrent_same_hash() {
    let (_dir, store) = store();
    let barrier = Arc::new(Barrier::new(8));
    let workers = (0..8)
        .map(|_| {
            let store = store.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                store.put(b"concurrent content").unwrap()
            })
        })
        .collect::<Vec<_>>();
    let digests = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();

    assert!(digests.iter().all(|digest| digest == &digests[0]));
    assert_eq!(store.read(&digests[0]).unwrap(), b"concurrent content");
}

#[test]
fn cas_gc_keeps_referenced() {
    let (_dir, store) = store();
    let referenced = store.put(b"keep").unwrap();
    let unreferenced = store.put(b"remove").unwrap();

    assert_eq!(
        store
            .collect_garbage(&[], std::slice::from_ref(&referenced))
            .unwrap(),
        1
    );
    assert_eq!(store.read(&referenced).unwrap(), b"keep");
    assert!(store.read(&unreferenced).is_err());
}

#[test]
fn put_repairs_corrupt_existing_object() {
    let (dir, store) = store();
    let digest = store.put(b"original").unwrap();
    fs::write(dir.path().join(digest.hash()), b"corrupt!").unwrap();

    assert_eq!(store.put(b"original").unwrap(), digest);
    assert_eq!(store.read(&digest).unwrap(), b"original");
}

#[test]
fn put_repairs_truncated_existing_object() {
    let (dir, store) = store();
    let digest = store.put(b"original contents").unwrap();
    fs::write(dir.path().join(digest.hash()), b"orig").unwrap();

    assert_eq!(store.put(b"original contents").unwrap(), digest);
    assert_eq!(store.read(&digest).unwrap(), b"original contents");
    assert_eq!(
        fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".tmp-"))
            .count(),
        0
    );
}

#[cfg(unix)]
#[test]
fn gc_removes_staging_files_with_valid_names() {
    let (dir, store) = store();
    let mut exited = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = exited.id();
    exited.wait().unwrap();
    let mut running = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let dead = dir.path().join(format!(".tmp-{dead_pid}-0"));
    let live = dir.path().join(format!(".tmp-{}-0", running.id()));
    let unrelated = dir.path().join(".tmp-not-a-pid");
    fs::write(&dead, b"partial").unwrap();
    fs::write(&live, b"in flight").unwrap();
    fs::write(&unrelated, b"keep").unwrap();

    let removed = store.collect_garbage(&[], &[]);
    running.kill().unwrap();
    running.wait().unwrap();

    assert_eq!(
        removed.unwrap(),
        0,
        "staging files are not counted as objects"
    );
    assert!(!dead.exists(), "stale staging file is collected");
    assert!(!live.exists(), "PID liveness does not keep staging files");
    assert!(
        unrelated.exists(),
        "names outside the staging pattern are kept"
    );
}
