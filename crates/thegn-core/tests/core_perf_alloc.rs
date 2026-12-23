//! Allocation regressions for pure core hot paths.
//!
//! Its own binary so the counting global allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::blame::parse_blame_porcelain;
use thegn_core::brief_render::render_brief;
use thegn_core::builder_tree::is_protected_path;

struct Counting;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::SeqCst);
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(live, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = ALLOCS.load(Ordering::SeqCst);
    let out = f();
    (out, ALLOCS.load(Ordering::SeqCst) - before)
}

fn peak_growth<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.load(Ordering::SeqCst);
    PEAK.store(base, Ordering::SeqCst);
    let out = f();
    (out, PEAK.load(Ordering::SeqCst).saturating_sub(base))
}

#[test]
fn core_hot_paths_stay_within_allocation_and_render_bounds() {
    let template = "{value}".repeat(4_096);
    let vars = vec![("value".to_string(), "x".repeat(16 * 1024))];
    let (rendered, peak) = peak_growth(|| render_brief(&template, &vars).unwrap());
    assert!(rendered.truncated);
    assert_eq!(rendered.rendered_bytes, 4_096 * 16 * 1024);
    assert!(rendered.text.len() <= thegn_core::agent_task::MAX_RENDERED_PROMPT_BYTES);
    assert!(
        peak < 4 * 1024 * 1024,
        "repeated-placeholder brief peaked at {peak} bytes"
    );

    let sha = "abc1234abc1234abc1234abc1234abc1234abc1234";
    let n = 4_096usize;
    let mut blame = String::new();
    writeln!(blame, "{sha} 1 1 1").unwrap();
    blame.push_str("author Alice\nauthor-time 1700000000\n\tline\n");
    for line in 2..=n {
        writeln!(blame, "{sha} {line} {line}").unwrap();
        blame.push_str("\tline\n");
    }
    let (rows, allocs) = measure(|| parse_blame_porcelain(&blame));
    assert_eq!(rows.len(), n);
    assert_eq!(rows[1].author, "Alice");
    assert!(
        allocs < 4 * n + 64,
        "blame parse made {allocs} allocations for {n} rows"
    );

    let (protected, allocs) = measure(|| {
        [
            is_protected_path(".git/config"),
            is_protected_path(".cargo/Credentials.toml"),
            is_protected_path(".config/GH/hosts.yml"),
            is_protected_path("src/main.rs"),
            is_protected_path("README.md"),
        ]
    });
    assert_eq!(protected, [true, true, true, false, false]);
    assert_eq!(allocs, 0, "protected-path scan allocated {allocs} times");
}
