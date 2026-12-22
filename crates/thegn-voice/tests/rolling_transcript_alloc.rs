//! Allocation regression check for an advancing rolling transcript window.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use thegn_voice::RollingTranscript;

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::SeqCst);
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

    let before = ALLOCS.load(Ordering::SeqCst);
    let mut same = RollingTranscript::default();
    let same_output = same.update(0, text);
    let same_allocs = ALLOCS.load(Ordering::SeqCst) - before;
    assert_eq!(same_output, text);

    let before = ALLOCS.load(Ordering::SeqCst);
    let mut advanced = RollingTranscript::default();
    let advanced_output = advanced.update(1, text);
    let advanced_allocs = ALLOCS.load(Ordering::SeqCst) - before;
    assert_eq!(advanced_output, text);

    assert_eq!(advanced_allocs, same_allocs);
}
