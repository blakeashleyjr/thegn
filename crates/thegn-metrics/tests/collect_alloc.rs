#![cfg(target_os = "linux")]
//! Allocation regression check for warmed Linux collectors.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_metrics::collect::{
    Collector, TickCtx,
    env::Env,
    frame::MonitorFrame,
    health::Health,
    linux::uptime::UptimeCollector,
};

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
fn warmed_uptime_sample_parses_in_place_without_allocating() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("uptime");
    std::fs::write(&path, b"10.00 20.00\n").expect("write");
    let mut collector = UptimeCollector::at(&path);
    assert_eq!(collector.discover(&Env::default()), Health::Ok);
    let mut frame = MonitorFrame::default();
    let ctx = TickCtx {
        tick: 1,
        now_ms: 1_000,
    };
    collector.sample(&ctx, &mut frame).expect("warm sample");
    let before = ALLOCS.load(Ordering::SeqCst);
    collector.sample(&ctx, &mut frame).expect("warmed sample");
    assert_eq!(ALLOCS.load(Ordering::SeqCst), before);
}
