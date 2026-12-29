//! Allocation-level regression checks for CI-log scanning helpers.
//!
//! A counting global allocator proves that a large log tail does not walk
//! every input line to retain a short suffix and that failure-line detection
//! does not allocate a lowercase copy per line. Its own binary, so the
//! allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::ci::line_is_failure;
use thegn_core::ci_log::bounded_tail;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::SeqCst);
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

/// The tests share one allocator, so they must not overlap.
static SERIAL: Mutex<()> = Mutex::new(());

/// Peak heap growth (over the starting live size) while `f` runs.
fn peak_growth<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let out = f();
    (out, PEAK.load(Ordering::SeqCst).saturating_sub(base))
}

#[test]
fn bounded_tail_allocates_only_the_retained_suffix() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for n in 0..100_000 {
        text.push_str(&format!("log line {n:06}\n"));
    }
    let expected: String = (99_990..100_000)
        .map(|n| format!("log line {n:06}\n"))
        .collect();

    let ((out, truncated), peak) = peak_growth(|| bounded_tail(&text, 10, 1 << 20));

    assert_eq!(out, expected);
    assert!(truncated);
    assert!(
        peak < 64 * 1024,
        "bounded_tail grew the heap by {peak} bytes for 10 retained lines"
    );
}

#[test]
fn failure_line_scan_does_not_allocate_per_line() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let lines = vec![
        "Compiling foo",
        "Running tests",
        "fine output",
        "##[error]Process completed with exit code 1",
        "error: cannot find symbol",
        "warning: deprecated",
        "thread 'main' panicked at src/lib.rs:1",
    ];

    let before = ALLOCS.load(Ordering::SeqCst);
    let mut hits = 0;
    for _ in 0..1_000 {
        for line in &lines {
            if line_is_failure(line) {
                hits += 1;
            }
        }
    }
    let allocations = ALLOCS.load(Ordering::SeqCst) - before;

    assert_eq!(hits, 3_000);
    assert_eq!(
        allocations,
        0,
        "line_is_failure allocated {allocations} times for {} lines",
        1_000 * lines.len()
    );
}
