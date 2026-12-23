//! Allocation regressions for chunk-scope admission checks.
//!
//! A counting global allocator makes pattern-preparation work observable, so
//! these tests fail if empty scopes prepare patterns again, if
//! `canonical_repo_relative_path` rebuilds Windows device names with `format!`,
//! or if `verdict` re-prepares a scope for every sibling. Its own binary, so
//! the allocator affects nothing else.
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::pipeline_chunk::{
    ActiveScope, ChunkScope, MatchError, ScopeVerdict, canonical_repo_relative_path, paths_overlap,
    verdict,
};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
/// The allocator counter is process-wide, so tests in this binary run serially.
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

fn allocations_since(before: usize) -> usize {
    ALLOCS.load(Ordering::SeqCst) - before
}

fn active(row: i64, files: Vec<String>) -> ActiveScope {
    ActiveScope {
        row,
        name: format!("chunk-{row}"),
        files,
    }
}

#[test]
fn empty_scope_comparisons_do_not_prepare_patterns() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let sibling_patterns: Vec<String> = (0..64).map(|n| format!("sibling-{n}.rs")).collect();
    let siblings: Vec<ActiveScope> = (0..8)
        .map(|row| active(row, sibling_patterns.clone()))
        .collect();
    let populated = ChunkScope {
        files: sibling_patterns,
        ..ChunkScope::default()
    };
    let empty = ChunkScope::default();
    let done = HashSet::new();
    let before = ALLOCS.load(Ordering::SeqCst);
    assert_eq!(verdict(&empty, &siblings, &done), ScopeVerdict::Ok);
    assert_eq!(paths_overlap(&[], &siblings[0].files), Ok(Vec::new()));
    assert_eq!(paths_overlap(&siblings[0].files, &[]), Ok(Vec::new()));
    assert_eq!(verdict(&populated, &[], &done), ScopeVerdict::Ok);
    assert_eq!(allocations_since(before), 0);

    // Excess counts are still refused even when no pair could exist.
    let too_many: Vec<String> = (0..65).map(|n| format!("f{n}.rs")).collect();
    assert_eq!(paths_overlap(&[], &too_many), Err(MatchError::OverBudget));
    assert_eq!(paths_overlap(&too_many, &[]), Err(MatchError::OverBudget));
    assert_eq!(
        verdict(&empty, &[active(1, too_many.clone())], &done),
        ScopeVerdict::Unknown(MatchError::OverBudget)
    );
    assert_eq!(
        verdict(
            &ChunkScope {
                files: too_many,
                ..ChunkScope::default()
            },
            &[active(1, Vec::new())],
            &done,
        ),
        ScopeVerdict::Unknown(MatchError::OverBudget)
    );
    // With no active siblings the `after:` axis still decides.
    let waiting = ChunkScope {
        after: vec!["chunk-2".to_string()],
        ..ChunkScope::default()
    };
    assert_eq!(
        verdict(&waiting, &[], &done),
        ScopeVerdict::UnmetAfter(vec!["chunk-2".to_string()])
    );
}

#[test]
fn canonical_paths_check_device_names_without_allocating() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let paths = [
        "crates/thegn-core/src/pipeline_chunk.rs",
        "docs/help/agent/pipeline.md",
        "crates/thegn-core/src/config_workflow.rs",
    ];
    let before = ALLOCS.load(Ordering::SeqCst);
    for path in paths {
        assert_eq!(canonical_repo_relative_path(path).as_deref(), Some(path));
    }
    // Two allocations per accepted path: the segment split and the normalized
    // return value. The old `format!` device-name check added 18 per segment.
    assert!(
        allocations_since(before) <= 12,
        "canonical path validation allocated {} times",
        allocations_since(before)
    );
}

#[test]
fn verdict_prepares_patterns_once_across_siblings() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let scope = ChunkScope {
        files: (0..32).map(|n| format!("new{n}.rs")).collect(),
        ..ChunkScope::default()
    };
    let siblings: Vec<ActiveScope> = (0..4)
        .map(|row| {
            let files = (0..32).map(|n| format!("sib{row}_{n}.rs")).collect();
            active(row, files)
        })
        .collect();
    let done = HashSet::new();
    let before = ALLOCS.load(Ordering::SeqCst);
    assert_eq!(verdict(&scope, &siblings, &done), ScopeVerdict::Ok);
    let allocated = allocations_since(before);
    // New: prepare five scopes of 32 patterns once (under 1k allocations) and
    // set up the NFA state for 4 * 32 * 32 disjoint pairs (~16k allocations).
    // The old per-pair validation, splitting and case-folding spent ~49k.
    assert!(allocated < 30_000, "verdict allocated {allocated} times");
}
