//! Allocation-level proof that response classification does not build a DOM.
//!
//! A counting global allocator records the live-heap high-water mark while
//! `classify_response` inspects a large, valid, shallow completion. The old
//! full-`serde_json::Value` parse materialized every choice, key and string in
//! the body; the selective `ErrorProbe` parser validates and discards skipped
//! members without retaining them. Its own binary, so the allocator affects
//! nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::proxy::classify::{FailKind, classify_response};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(live, Ordering::SeqCst);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Peak heap growth (over the starting live size) while `f` runs.
fn peak_growth<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let out = f();
    (out, PEAK.load(Ordering::SeqCst).saturating_sub(base))
}

#[test]
fn a_large_shallow_completion_classifies_without_building_a_dom() {
    // Build the ~170 KiB completion before measuring: each choice is a small
    // object, so a full-DOM parse holds every Value, key and string alive at
    // once, while classification only reads the missing top-level `error`.
    let choices = "{\"text\":\"token\"},".repeat(10_000);
    let body = format!(r#"{{"id":"x","choices":[{choices}{{}}],"usage":{{}}}}"#);
    let ((kind, reason), peak) = peak_growth(|| classify_response(200, body.as_bytes()));
    assert_eq!(kind, FailKind::Serve);
    assert!(reason.is_empty());
    assert!(peak < 64 * 1024, "peak heap growth {peak} bytes");
}
