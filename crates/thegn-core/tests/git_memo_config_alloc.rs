//! Allocation regression check for fingerprinting git config.
//!
//! `origin_fingerprint` reads every config file git would read on each call,
//! and it used to copy the whole file (and then every line) to lowercase
//! before scanning for `onbranch:` / `[includeif`. The scan now works in
//! place, so a config with thousands of lines must not cost more allocations
//! than an equal-sized config with one line. Its own binary, so the counting
//! allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::git_memo::origin_fingerprint;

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

/// The allocator counter is process-wide, so this test must run alone.
static SERIAL: Mutex<()> = Mutex::new(());

fn allocated_by<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = ALLOCS.load(Ordering::SeqCst);
    let out = f();
    (out, ALLOCS.load(Ordering::SeqCst) - before)
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    move |key| map.get(key).cloned()
}

#[test]
fn many_config_lines_do_not_allocate_per_line() {
    let _guard = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let temp = tempfile::tempdir().expect("tempdir");
    let base = temp.path();
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = base.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let env = env_of(&[
        ("HOME", home.to_str().unwrap()),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ]);

    // Equal-sized configs: thousands of short comment lines versus one long
    // comment line. The old scan lowercased every line into a fresh String, so
    // the many-line file allocated once per line.
    let many = "# x\n".repeat(4_000);
    let few = format!("# {}\n", "x".repeat(many.len() - 3));
    assert_eq!(many.len(), few.len());

    let config = repo.join(".git/config");
    std::fs::write(&config, &few).unwrap();
    assert!(
        origin_fingerprint(&repo, &env).is_some(),
        "warm-up print must succeed"
    );

    let (few_print, few_allocs) = allocated_by(|| origin_fingerprint(&repo, &env));
    assert!(few_print.is_some(), "one-line config must fingerprint");

    std::fs::write(&config, &many).unwrap();
    let (many_print, many_allocs) = allocated_by(|| origin_fingerprint(&repo, &env));
    assert!(many_print.is_some(), "many-line config must fingerprint");

    assert!(
        many_allocs <= few_allocs + 16,
        "many-line config allocated {many_allocs} times vs {few_allocs} for the same bytes"
    );
}
