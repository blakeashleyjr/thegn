//! Allocation regression for appending an Anthropic SSE event into a reserved buffer.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use thegn_proxy::anthropic_stream::AnthropicSink;

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
/// The allocator counter is process-wide, so this test must run alone.
static SERIAL: Mutex<()> = Mutex::new(());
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
fn reserved_event_append_does_not_allocate() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let mut out = Vec::with_capacity(512);
    let data = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "hello"},
    });
    let before = ALLOCS.load(Ordering::SeqCst);
    AnthropicSink::push_event(&mut out, "content_block_delta", data);
    let after = ALLOCS.load(Ordering::SeqCst);
    assert_eq!(
        after - before,
        0,
        "push_event allocated while appending a preconstructed event"
    );
    let framed = String::from_utf8(out).unwrap();
    assert!(framed.starts_with("event: content_block_delta\ndata: "));
    assert!(framed.ends_with("\n\n"));
    assert!(framed.contains("\"text\":\"hello\""));
}
