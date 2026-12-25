//! Allocation regression check for `grants::glob_match`'s DP table.
//!
//! The matcher rotates three value-sized rows instead of allocating a fresh
//! row for every pattern byte. The counting allocator pins that bound so a
//! per-pattern-byte allocation cannot be reintroduced while the semantic
//! oracle and early-rejection tests still pass. Its own binary, so the
//! allocator affects nothing else.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use thegn_core::grants::glob_match;

struct Counting;
thread_local! {
    /// Per thread: the test harness allocates on its own thread meanwhile.
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.set(ALLOCS.get() + 1);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn glob_match_allocations_stay_bounded_as_the_pattern_grows() {
    for segments in [4usize, 64, 256] {
        let value = "a".repeat(segments);
        // Wildcard at both ends, and literal ends with a wildcard middle.
        let patterns = [
            format!("{}*", "*a".repeat(segments)),
            format!("a{}", "*a".repeat(segments - 1)),
        ];
        for pattern in &patterns {
            let before = ALLOCS.get();
            let matched = glob_match(pattern, &value);
            let allocated = ALLOCS.get() - before;
            assert!(matched, "{pattern:?} should match {value:?}");
            assert!(
                allocated <= 3,
                "glob_match allocated {allocated} blocks for a {}-byte pattern",
                pattern.len()
            );
        }
    }
}
