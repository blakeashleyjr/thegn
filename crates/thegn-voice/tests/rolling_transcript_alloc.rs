//! Allocation regression check for an advancing rolling transcript window.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use thegn_voice::RollingTranscript;

struct Counting;
// Count per thread: the libtest harness thread allocates concurrently with the
// test, so a process-wide counter makes the exact comparison below racy.
// Const-initialized and non-dropping, so access never allocates.
thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|count| count.set(count.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}
#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn advancing_window_splits_new_words_once() {
    let text = "one two three four five six seven eight";

    let before = ALLOCS.get();
    let mut same = RollingTranscript::default();
    let same_output = same.update(0, text);
    let same_allocs = ALLOCS.get() - before;
    assert_eq!(same_output, text);

    let before = ALLOCS.get();
    let mut advanced = RollingTranscript::default();
    let advanced_output = advanced.update(1, text);
    let advanced_allocs = ALLOCS.get() - before;
    assert_eq!(advanced_output, text);

    assert_eq!(advanced_allocs, same_allocs);
}
