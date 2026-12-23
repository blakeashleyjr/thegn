//! Allocation regression for brief rendering.
//!
//! One hot path per binary: the counting global allocator is process-wide, so each
//! binary holds exactly one #[test]. Add a new perf_alloc_<path>.rs for a new hot
//! path instead of appending here (THE-4388).

#[path = "support/counting_alloc.rs"]
mod counting_alloc;

use counting_alloc::{peak_growth, Counting};
use thegn_core::brief_render::render_brief;

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn repeated_placeholder_brief_stays_within_peak_and_render_bounds() {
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
}
