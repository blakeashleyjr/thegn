//! Allocation proof that decoding a request transport moves chunk values out
//! of the environment instead of cloning them and preallocates the JSON buffer.
//!
//! Its own binary, so the counting allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use thegn_sandbox_proto::win::{
    ProtoError, WIN_PROTO_VERSION, WinJobLimits, WinMode, WinSandboxRequest, WinStdio,
    decode_request_env, encode_request_env,
};

struct Counting;

static TOTAL: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            TOTAL.fetch_add(layout.size(), Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// The counter is process-wide, so the tests in this binary run one at a time:
/// each holds this for its whole body, setup allocations included.
static MEASURING: Mutex<()> = Mutex::new(());

fn measure_alone() -> MutexGuard<'static, ()> {
    MEASURING.lock().unwrap_or_else(|e| e.into_inner())
}

fn allocated_bytes<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = TOTAL.load(Ordering::SeqCst);
    let out = f();
    (out, TOTAL.load(Ordering::SeqCst).saturating_sub(base))
}

#[test]
fn decoding_request_env_moves_chunks_instead_of_cloning_them() {
    let _alone = measure_alone();
    let request = WinSandboxRequest {
        version: WIN_PROTO_VERSION,
        mode: WinMode::Job,
        argv: vec![r"C:\work\app.exe".to_owned()],
        cwd: r"C:\work".to_owned(),
        env: vec![("BIG".to_owned(), "x".repeat(512 * 1024))],
        job: WinJobLimits::default(),
        mxc: None,
        stdio: WinStdio::Console,
        profile_name: None,
        status_path: None,
    };
    // Enough retained workload entries that rebuilding the environment would
    // allocate roughly 96 KiB of tuple storage on a 64-bit target.
    let mut keep = vec![("KEEP".to_owned(), "value".to_owned())];
    for index in 0..2048 {
        keep.push((format!("WORKLOAD_{index}"), format!("value-{index}")));
    }

    // A duplicate key fails before JSON assembly, isolating the chunk scrub:
    // cloning the 512 KiB of chunk values would allocate hundreds of KiB, and
    // rebuilding the retained environment would allocate about 96 KiB more.
    let mut env = keep.clone();
    env.extend(encode_request_env(&request).unwrap());
    let first_chunk = keep.len();
    assert!(
        env.len() > first_chunk + 3,
        "expected a multi-chunk transport"
    );
    env[first_chunk + 1].0 = env[first_chunk].0.clone();
    let (result, duplicate_allocated) = allocated_bytes(|| decode_request_env(&mut env));
    assert_eq!(result, Err(ProtoError::DuplicateChunk(0)));
    assert_eq!(env, keep);
    assert!(
        duplicate_allocated < 64 * 1024,
        "decoding copied chunks or rebuilt retained env: allocated {duplicate_allocated} bytes"
    );

    // A valid request also streams the moved chunks into one preallocated JSON
    // string instead of regrowing it chunk by chunk.
    let mut env = keep.clone();
    env.extend(encode_request_env(&request).unwrap());
    let (result, decode_allocated) = allocated_bytes(|| decode_request_env(&mut env));
    assert_eq!(result, Ok(request));
    assert_eq!(env, keep);
    assert!(
        decode_allocated < 1536 * 1024,
        "decoding regrew the JSON buffer and copied chunks: allocated {decode_allocated} bytes"
    );
}

#[test]
fn decoding_a_hostile_request_env_allocates_nothing_per_overflow_entry() {
    let _alone = measure_alone();
    // Thousands of request-prefixed entries with long keys and large values:
    // far past the chunk count and the per-chunk size a transport may carry.
    let hostile = |env: &mut Vec<(String, String)>, key: &dyn Fn(usize) -> String| {
        for index in 0..4096 {
            env.push((key(index), "x".repeat(16 * 1024)));
        }
    };
    let keep = vec![("KEEP".to_owned(), "value".to_owned())];

    // Copying each 1 KiB key suffix would allocate about 4 MiB, and collecting
    // every entry before checking the bounds about 200 KiB of tuple storage.
    let mut env = keep.clone();
    hostile(&mut env, &|index| {
        format!("THEGN_WINSB_REQ_{index}{}", "k".repeat(1024))
    });
    let (result, allocated) = allocated_bytes(|| decode_request_env(&mut env));
    assert_eq!(result, Err(ProtoError::RequestTooLarge));
    assert_eq!(env, keep);
    assert!(
        allocated < 16 * 1024,
        "decoding held or copied overflow entries: allocated {allocated} bytes"
    );

    // Well-formed keys with oversized values are dropped the same way.
    let mut env = keep.clone();
    hostile(&mut env, &|index| format!("THEGN_WINSB_REQ_{index}"));
    let (result, allocated) = allocated_bytes(|| decode_request_env(&mut env));
    assert_eq!(result, Err(ProtoError::RequestTooLarge));
    assert_eq!(env, keep);
    assert!(
        allocated < 16 * 1024,
        "decoding held or copied overflow entries: allocated {allocated} bytes"
    );
}
