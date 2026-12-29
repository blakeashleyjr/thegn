//! Allocation proof that one `--set` scalar override does not deep-clone the
//! whole serialized config tree.
//!
//! The config carries a large unrelated map, and the override is deliberately
//! type-invalid so deserialization fails before rebuilding a config. The only
//! large work left is serializing the tree once; the removed `tree.clone()`
//! doubled it. Its own binary, so the counting allocator affects nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_core::config::{Config, EnvSource};

struct Counting;

static TOTAL: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        TOTAL.fetch_add(layout.size(), Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

struct EmptyEnv;

impl EnvSource for EmptyEnv {
    fn get(&self, _key: &str) -> Option<String> {
        None
    }
}

fn allocated_while<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = TOTAL.load(Ordering::SeqCst);
    let out = f();
    (out, TOTAL.load(Ordering::SeqCst).saturating_sub(before))
}

#[test]
fn a_scalar_override_does_not_clone_the_whole_config_tree() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    // As large as the config scanner's work limit admits, so the identity
    // table dominates the serialized tree.
    const ENTRIES: usize = 60;
    const VALUE_BYTES: usize = 4096;
    let value = "x".repeat(VALUE_BYTES);
    let mut body = String::from("base_branch = \"trunk\"\n[identities.big.accounts]\n");
    for i in 0..ENTRIES {
        body.push_str(&format!("p{i:04} = \"{value}\"\n"));
    }
    std::fs::write(&path, &body).unwrap();

    let env = EmptyEnv;
    let load = |overrides: &[String]| {
        Config::try_load_layered(&env, overrides, Some(path.clone())).unwrap()
    };

    let overrides = vec!["repo_scan_depth=deep".to_string()];

    // Warm the process-wide loader caches (legacy-key scan, duration cache,
    // the config schema an override is checked against) so the measured calls
    // differ only in per-call work.
    for warm in [load(&[]), load(&overrides)] {
        assert_eq!(warm.base_branch, "trunk");
    }

    let (base_cfg, base_bytes) = allocated_while(|| load(&[]));
    let tree_bytes = serde_json::to_vec(&base_cfg).unwrap().len();
    let base_depth = base_cfg.repo_scan_depth;

    let (override_cfg, override_bytes) = allocated_while(|| load(&overrides));
    // The rejected override leaves the config untouched.
    assert_eq!(override_cfg.repo_scan_depth, base_depth);

    // Serializing the config tree is inherent; cloning it a second time is
    // not. Allow 1.5x the serialized tree for the former, well below the 2x
    // the removed `tree.clone()` cost.
    let extra = override_bytes.saturating_sub(base_bytes);
    assert!(
        extra < tree_bytes + tree_bytes / 2,
        "override allocated {extra} bytes above the no-override load; tree is {tree_bytes} bytes"
    );
}
