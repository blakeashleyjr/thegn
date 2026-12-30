//! Allocation regression check for assignment verification.
//!
//! Signing and verification must hash the authenticator-cleared canonical
//! encoding from borrowed fields: cloning the assignment strings and encoding
//! them into a temporary buffer would transiently allocate roughly twice the
//! near-1 MiB frame. Its own binary, so the counting allocator sees only this
//! test's allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_guest_proto::{Assignment, sign_assignment, verify_assignment};

struct Counting;

static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Far below the ~1 MiB of assignment strings, but above any small fixed
/// overhead a future implementation might legitimately add.
const MAX_VERIFY_ALLOC_BYTES: usize = 64 * 1024;

#[test]
fn verifying_a_large_assignment_does_not_allocate() {
    let key = [0x5a; 32];
    // Three ~340 KiB fields put the assignment close to the 1 MiB frame limit.
    let field = "x".repeat(340 * 1024);
    let mut assignment = Assignment {
        run_id: field.clone(),
        attempt_id: field.clone(),
        worker_id: field,
        epoch: 7,
        lease_deadline_ms: 9000,
        authenticator: Vec::new(),
    };
    sign_assignment(&mut assignment, &key).unwrap();

    let before = ALLOCATED_BYTES.load(Ordering::SeqCst);
    verify_assignment(&assignment, &key, 0).unwrap();
    let allocated = ALLOCATED_BYTES
        .load(Ordering::SeqCst)
        .saturating_sub(before);
    assert!(
        allocated < MAX_VERIFY_ALLOC_BYTES,
        "verifying a large assignment allocated {allocated} bytes"
    );
}
