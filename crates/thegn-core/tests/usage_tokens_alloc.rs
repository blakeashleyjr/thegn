//! Allocation regression checks for the transcript token fold and its
//! top-N view. The fold walks every line of up to thousands of transcripts on
//! each rollup scan, and `top_models` runs on the panel's render path.
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use thegn_core::usage_tokens::{TokenRollup, TranscriptTokens, fold_transcript};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
/// The allocator counter is process-wide, so these tests must run alone.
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

const LINES: usize = 500;

fn usage_line(i: usize) -> String {
    format!(
        r#"{{"requestId":"req-{i}","uuid":"u-{i}","timestamp":"2026-08-22T10:00:00.000Z","cwd":"/home/u/code/thegn","message":{{"id":"msg-{i}","model":"claude-x","usage":{{"input_tokens":3,"output_tokens":2}}}}}}"#
    )
}

#[test]
fn lines_without_usage_do_not_allocate() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    // The common transcript line: user / tool traffic with identity fields
    // but no usage block. Owning `uuid`, `timestamp` and `cwd` used to cost
    // three allocations for every one of them.
    let mut text = String::new();
    for i in 0..LINES {
        text.push_str(&format!(
            r#"{{"type":"user","uuid":"u-{i}","timestamp":"2026-08-22T10:00:00.000Z","cwd":"/home/u/code/thegn","message":{{"role":"user","content":"hello"}}}}"#
        ));
        text.push('\n');
    }
    let mut seen = HashSet::new();
    let mut acc = TokenRollup::default();
    let before = ALLOCS.load(Ordering::SeqCst);
    fold_transcript(text.as_bytes(), "fallback", &mut seen, &mut acc);
    let spent = ALLOCS.load(Ordering::SeqCst) - before;
    assert_eq!(acc.records, 0);
    assert!(
        spent < LINES / 10,
        "{spent} allocations for {LINES} usage-free lines"
    );
}

#[test]
fn counted_records_allocate_only_their_dedup_key() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    // Warm the buckets: after the first record the day, model and project
    // already exist, so a further record must not allocate their keys again.
    let mut seen = HashSet::with_capacity(2 * LINES);
    let mut acc = TokenRollup::default();
    fold_transcript(usage_line(0).as_bytes(), "fallback", &mut seen, &mut acc);
    let mut text = String::new();
    for i in 1..=LINES {
        text.push_str(&usage_line(i));
        text.push('\n');
    }
    let before = ALLOCS.load(Ordering::SeqCst);
    fold_transcript(text.as_bytes(), "fallback", &mut seen, &mut acc);
    let spent = ALLOCS.load(Ordering::SeqCst) - before;
    assert_eq!(acc.records, LINES + 1);
    assert_eq!(acc.by_project.len(), 1);
    // One owned dedup key per record is inherent (`seen` keeps it); anything
    // past that is per-record waste.
    assert!(
        spent <= LINES + LINES / 10,
        "{spent} allocations for {LINES} counted records"
    );
}

#[test]
fn top_clones_only_the_buckets_it_returns() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let mut rollup = TokenRollup::default();
    for i in 0..200u64 {
        rollup.by_model.insert(
            format!("model-{i:03}"),
            TranscriptTokens {
                input: i,
                ..Default::default()
            },
        );
    }
    let before = ALLOCS.load(Ordering::SeqCst);
    let top = rollup.top_models(3);
    let spent = ALLOCS.load(Ordering::SeqCst) - before;
    assert_eq!(
        top.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["model-199", "model-198", "model-197"]
    );
    // A scratch vector, the result vector, and the three returned keys.
    assert!(spent <= 5, "{spent} allocations to pick the top 3 of 200");
}
