//! Allocation proof that decoding a request transport moves chunk values out
//! of the environment instead of cloning them and preallocates the JSON buffer.
//!
//! Its own binary, so the counting allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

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

fn allocated_bytes<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = TOTAL.load(Ordering::SeqCst);
    let out = f();
    (out, TOTAL.load(Ordering::SeqCst).saturating_sub(base))
}

#[test]
fn decoding_request_env_moves_chunks_instead_of_cloning_them() {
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
    let keep = [("KEEP".to_owned(), "value".to_owned())];

    // A duplicate key fails before JSON assembly, isolating the chunk scrub:
    // cloning the 512 KiB of chunk values would allocate hundreds of KiB.
    let mut env = keep.to_vec();
    env.extend(encode_request_env(&request).unwrap());
    assert!(env.len() > 3, "expected a multi-chunk transport");
    env[2].0 = env[1].0.clone();
    let (result, duplicate_allocated) = allocated_bytes(|| decode_request_env(&mut env));
    assert_eq!(result, Err(ProtoError::DuplicateChunk(0)));
    assert_eq!(env, keep);
    assert!(
        duplicate_allocated < 64 * 1024,
        "decoding cloned the 512 KiB chunk values: allocated {duplicate_allocated} bytes"
    );

    // A valid request also streams the moved chunks into one preallocated JSON
    // string instead of regrowing it chunk by chunk.
    let mut env = keep.to_vec();
    env.extend(encode_request_env(&request).unwrap());
    let (result, decode_allocated) = allocated_bytes(|| decode_request_env(&mut env));
    assert_eq!(result, Ok(request));
    assert_eq!(env, keep);
    assert!(
        decode_allocated < 1536 * 1024,
        "decoding regrew the JSON buffer and copied chunks: allocated {decode_allocated} bytes"
    );
}
