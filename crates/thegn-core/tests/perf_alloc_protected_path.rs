//! Allocation regression for protected path scans.
//!
//! One hot path per binary: the counting global allocator is process-wide, so each
//! binary holds exactly one #[test]. Add a new perf_alloc_<path>.rs for a new hot
//! path, and prefix its test name with perf_alloc so nextest's positional filter
//! selects it (THE-4388).

#[path = "support/counting_alloc.rs"]
mod counting_alloc;

use counting_alloc::{measure, Counting};
use thegn_core::builder_tree::is_protected_path;

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn perf_alloc_protected_path_scan_does_not_allocate() {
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
