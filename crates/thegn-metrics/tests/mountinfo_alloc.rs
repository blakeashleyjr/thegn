//! Allocation regression for clean mountinfo rows.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use thegn_metrics::collect::parse::mountinfo::{group_mounts, parse_mountinfo};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::SeqCst);
        unsafe { System.realloc(pointer, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn clean_mountinfo_rows_avoid_per_path_scratch_allocations() {
    const ROWS: usize = 128;
    let mut input = String::new();
    for index in 0..ROWS {
        input.push_str(&format!(
            "{} 0 {}:{} / /mnt/disk{} rw - ext4 /dev/sda{} rw\n",
            index + 1,
            index + 1,
            index,
            index,
            index
        ));
    }

    ALLOCS.store(0, Ordering::SeqCst);
    let rows = parse_mountinfo(&input);
    let allocations = ALLOCS.load(Ordering::SeqCst);
    assert_eq!(rows.len(), ROWS);
    assert!(
        allocations <= ROWS * 6,
        "clean mount rows allocated {allocations} times; scratch paths should stay below 6 per row"
    );

    let groups = group_mounts(rows);
    assert_eq!(groups.len(), ROWS);
    assert_eq!(groups[0].0[0].mount, "/mnt/disk0");
    assert_eq!(
        groups[ROWS - 1].0[0].mount,
        format!("/mnt/disk{}", ROWS - 1)
    );
    assert!(groups.iter().all(|(_, extra)| *extra == 0));
}
