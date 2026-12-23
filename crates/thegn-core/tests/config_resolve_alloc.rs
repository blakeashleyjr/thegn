//! Allocation regression for the implicit-local env resolve path.
//!
//! Resolving the implicit `"default"` env returns the clamped base sandbox and
//! the environment's sandbox, so the base is copied once for each. The old code
//! cloned the whole `SandboxConfig` a third time just to keep a local `base`
//! beside the returned `ResolvedRepoSandbox`; a uniquely sized `sandbox.image`
//! makes that extra full clone observable as one more allocation of its size.
//! Its own binary, so the counting allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use thegn_core::config::Config;
use thegn_core::config_resolve::{Approvals, resolve_environment};
use thegn_core::remote::GitLoc;
use thegn_core::sandbox_pin::EnvSelection;

struct Counting;

static TARGET_SIZE: AtomicUsize = AtomicUsize::new(0);
static MATCHES: AtomicUsize = AtomicUsize::new(0);
static COUNTING: AtomicBool = AtomicBool::new(false);
/// The counters are process-wide, so tests in this binary must run alone.
static SERIAL: Mutex<()> = Mutex::new(());

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::SeqCst) && layout.size() == TARGET_SIZE.load(Ordering::SeqCst) {
            MATCHES.fetch_add(1, Ordering::SeqCst);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// An odd, non-buffer size so no unrelated allocation shares the image length.
const IMAGE_LEN: usize = 12_347;

#[test]
fn implicit_local_resolve_copies_the_image_once_per_returned_sandbox() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let image = "x".repeat(IMAGE_LEN);
    let cfg: Config = toml::from_str(&format!("[sandbox]\nimage = {image:?}\n")).unwrap();
    assert_eq!(cfg.sandbox.image.len(), IMAGE_LEN);
    let repo = tempfile::tempdir().unwrap();
    let loc = GitLoc::Local(repo.path().to_path_buf());

    TARGET_SIZE.store(IMAGE_LEN, Ordering::SeqCst);
    MATCHES.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let (env, resolved) = resolve_environment(
        &cfg,
        repo.path(),
        &loc,
        repo.path(),
        &EnvSelection::none(),
        &Approvals::deny_all(),
    );
    COUNTING.store(false, Ordering::SeqCst);

    assert_eq!(env.sandbox.image.len(), IMAGE_LEN);
    assert_eq!(resolved.sandbox.image.len(), IMAGE_LEN);
    assert_eq!(
        MATCHES.load(Ordering::SeqCst),
        2,
        "the resolved sandbox and the env sandbox each own one copy of the image; \
         restoring the extra SandboxConfig clone adds a third"
    );
}
