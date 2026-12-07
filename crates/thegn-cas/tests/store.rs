use std::{
    fs,
    sync::{Arc, Barrier},
    thread,
};

use thegn_cas::{Digest, ObjectStore};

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
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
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
fn cas_partial_write_invisible() {
    let (dir, store) = store();
    let bytes = vec![42; 8 * 1024 * 1024];
    let digest = Digest::of(&bytes);
    let destination = dir.path().join(digest.hash());
    let writer_store = store.clone();
    let writer = thread::spawn(move || writer_store.put(&bytes).unwrap());

    while !writer.is_finished() {
        match fs::read(&destination) {
            Ok(visible) => assert_eq!(Digest::of(&visible), digest),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("failed to inspect object path: {error}"),
        }
        thread::yield_now();
    }
    assert_eq!(writer.join().unwrap(), digest);
    assert_eq!(store.read(&digest).unwrap().len(), digest.size_bytes() as usize);
}

#[test]
fn cas_gc_keeps_referenced() {
    let (_dir, store) = store();
    let referenced = store.put(b"keep").unwrap();
    let unreferenced = store.put(b"remove").unwrap();

    assert_eq!(store.collect_garbage(&[referenced.clone()]).unwrap(), 1);
    assert_eq!(store.read(&referenced).unwrap(), b"keep");
    assert!(store.read(&unreferenced).is_err());
}

