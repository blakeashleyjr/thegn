//! Peak-allocation proof that signing an assignment does not clone its
//! previous authenticator before replacing it.
//!
//! Its own binary, so the counting allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use thegn_guest_proto::{Assignment, sign_assignment};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(live, Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn peak_growth<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let out = f();
    (out, PEAK.load(Ordering::SeqCst).saturating_sub(base))
}

#[test]
fn signing_replaces_an_existing_authenticator_without_cloning_it() {
    let key = [0x5a; 32];
    let mut warm = Assignment {
        run_id: "warm".into(),
        attempt_id: "warm".into(),
        worker_id: "warm".into(),
        epoch: 1,
        lease_deadline_ms: 2,
        authenticator: Vec::new(),
    };
    // Warm the digest backend so one-time feature detection is not measured.
    sign_assignment(&mut warm, &key).unwrap();

    let mut assignment = Assignment {
        run_id: "run-1".into(),
        attempt_id: "attempt-1".into(),
        worker_id: "worker-1".into(),
        epoch: 7,
        lease_deadline_ms: 9000,
        authenticator: vec![0x11; 512 * 1024],
    };
    let (result, peak) = peak_growth(|| sign_assignment(&mut assignment, &key));
    result.unwrap();
    let mut clean = Assignment {
        run_id: "run-1".into(),
        attempt_id: "attempt-1".into(),
        worker_id: "worker-1".into(),
        epoch: 7,
        lease_deadline_ms: 9000,
        authenticator: Vec::new(),
    };
    sign_assignment(&mut clean, &key).unwrap();
    assert_eq!(assignment.authenticator, clean.authenticator);
    assert!(
        peak < 64 * 1024,
        "signing duplicated the 512 KiB previous authenticator: peak growth {peak} bytes"
    );
}
