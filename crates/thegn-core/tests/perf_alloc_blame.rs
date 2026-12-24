//! Allocation regression for blame porcelain parsing.
//!
//! One hot path per binary: the counting global allocator is process-wide, so each
//! binary holds exactly one #[test]. Add a new perf_alloc_<path>.rs for a new hot
//! path, and prefix its test name with perf_alloc so nextest's positional filter
//! selects it (THE-4388).

#[path = "support/counting_alloc.rs"]
mod counting_alloc;

use counting_alloc::{measure, Counting};
use std::fmt::Write as _;
use thegn_core::blame::parse_blame_porcelain;

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn perf_alloc_blame_parse_scales_linearly() {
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
}
