//! Allocation regression check for `parse_conversation`.
//!
//! `parse_conversation` must borrow the comment and review node arrays instead
//! of deep-cloning them before mapping. A counting global allocator records
//! the bytes allocated while parsing, so this test fails if either array is
//! cloned: the old implementation allocated both the cloned JSON nodes and the
//! owned parsed fields. Its own binary, so the allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::forge::model::parse_conversation;

struct Counting;

static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);
/// The allocator counter is process-wide, so this test must run alone.
static SERIAL: Mutex<()> = Mutex::new(());

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const BODY_BYTES: usize = 64 * 1024;
const COMMENTS: usize = 16;
const REVIEWS: usize = 16;

fn conversation() -> (serde_json::Value, usize) {
    let body = "x".repeat(BODY_BYTES);
    let comments: Vec<serde_json::Value> = (0..COMMENTS)
        .map(|i| {
            serde_json::json!({
                "author": {"login": format!("commenter-{i}")},
                "body": body.clone(),
                "createdAt": "2026-06-11T10:00:00Z",
                "id": format!("COMMENT_{i}"),
            })
        })
        .collect();
    let reviews: Vec<serde_json::Value> = (0..REVIEWS)
        .map(|i| {
            serde_json::json!({
                "author": {"login": format!("reviewer-{i}")},
                "state": "APPROVED",
                "body": body.clone(),
                "submittedAt": "2026-06-11T11:00:00Z",
            })
        })
        .collect();
    let value = serde_json::json!({
        "data": {"repository": {"pullRequest": {
            "comments": {"nodes": comments},
            "reviews": {"nodes": reviews},
        }}}
    });
    (value, body.len() * (COMMENTS + REVIEWS))
}

#[test]
fn parse_conversation_borrows_comment_and_review_arrays() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let (value, body_total) = conversation();
    // Warm up any first-call allocations before measuring.
    {
        let warm = parse_conversation(&value);
        assert_eq!(warm.comments.len(), COMMENTS);
        assert_eq!(warm.reviews.len(), REVIEWS);
    }
    ALLOCATED_BYTES.store(0, Ordering::SeqCst);
    let conv = parse_conversation(&value);
    let allocated = ALLOCATED_BYTES.load(Ordering::SeqCst);

    assert_eq!(conv.comments.len(), COMMENTS);
    assert_eq!(conv.comments[0].author, "commenter-0");
    assert_eq!(conv.comments[0].id, "COMMENT_0");
    assert_eq!(conv.comments[COMMENTS - 1].body.len(), BODY_BYTES);
    assert_eq!(conv.reviews.len(), REVIEWS);
    assert_eq!(conv.reviews[0].author, "reviewer-0");
    assert_eq!(conv.reviews[0].state, "APPROVED");
    assert_eq!(conv.reviews[REVIEWS - 1].body.len(), BODY_BYTES);

    // The parsed output copies each body once. Deep-cloning both node arrays
    // before mapping allocated a second full copy, so bound the total below
    // that (bodies total + 50% covers metadata and vector growth).
    let limit = body_total + body_total / 2;
    assert!(
        allocated < limit,
        "parse_conversation allocated {allocated} bytes; \
         duplicating the node arrays costs above {limit} bytes"
    );
}
