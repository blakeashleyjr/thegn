//! Allocation-level proof that encoding a partial issue cache entry does not
//! deep-clone the cached issue list before serialization.
//!
//! Its own binary, so the counting allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::issue::{Issue, IssueCacheEntry, IssueCachePartial};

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

/// The allocator counter is process-wide, so tests must not overlap.
static SERIAL: Mutex<()> = Mutex::new(());

#[test]
fn partial_cache_entry_encoding_does_not_clone_cached_issues() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let mut issues = Vec::new();
    for n in 0..256 {
        issues.push(Issue {
            id: format!("linear:ABC-{n}"),
            number: format!("ABC-{n}"),
            provider: "linear".to_string(),
            title: format!("Issue title {n} with a reasonably long description"),
            body: Some(format!("body text for issue {n}")),
            assignees: vec!["alice".to_string()],
            labels: vec!["bug".to_string()],
            url: format!("https://example.invalid/ABC-{n}"),
            integration_urls: vec![format!("https://example.invalid/repo/{n}")],
            branch_hint: Some(format!("abc-{n}-fix")),
            project_ids: vec![format!("project-{n}")],
            blocked_by: vec!["ABC-0".to_string()],
            account: Some("work".to_string()),
            ..Default::default()
        });
    }
    let entry = IssueCacheEntry {
        issues,
        partial: Some(IssueCachePartial {
            account: "work".into(),
            reason: "page cap".into(),
            checked_at_ms: 7,
            showing_last_good: None,
        }),
    };
    let before = ALLOCS.load(Ordering::SeqCst);
    let encoded = entry.to_json().unwrap();
    let allocations = ALLOCS.load(Ordering::SeqCst) - before;
    assert!(!encoded.is_empty());
    // Serializer output-buffer growth is a handful of reallocations. Cloning
    // every issue (its Strings and Vecs) would allocate dozens per row.
    assert!(
        allocations < 512,
        "partial cache encoding made {allocations} allocations"
    );
}
