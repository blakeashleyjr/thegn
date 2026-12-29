//! Test-binary-only allocation counter for bridge performance regressions.
//! Shipping builds keep the default allocator. The const, non-dropping TLS
//! scope only counts allocations made by the measuring thread.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Counts {
    pub(crate) requested_bytes: u64,
}

thread_local! { static ACTIVE: Cell<Option<Counts>> = const { Cell::new(None) }; }

struct CountingSystem;
#[global_allocator]
static ALLOCATOR: CountingSystem = CountingSystem;

fn record(update: impl FnOnce(&mut Counts)) {
    // Const Cell TLS needs no allocator or destructor. Thread teardown may make
    // it inaccessible, in which case no measurement scope can be active.
    let _active_thread = ACTIVE.try_with(|slot| {
        if let Some(mut value) = slot.get() {
            update(&mut value);
            slot.set(Some(value));
        }
    });
}

// SAFETY: every allocator operation forwards exactly the caller's pointer,
// layout and size to System; instrumentation neither allocates nor accesses
// allocated memory.
unsafe impl GlobalAlloc for CountingSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(|c| {
            c.requested_bytes = c.requested_bytes.saturating_add(layout.size() as u64);
        });
        // SAFETY: the caller upholds `alloc`'s contract for `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(|c| {
            c.requested_bytes = c.requested_bytes.saturating_add(layout.size() as u64);
        });
        // SAFETY: the caller upholds `alloc_zeroed`'s contract for `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(|c| {
            c.requested_bytes = c.requested_bytes.saturating_add(size as u64);
        });
        // SAFETY: `ptr` came from `System` through this allocator with `layout`;
        // the caller upholds the rest of `realloc`'s contract.
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` through this allocator with `layout`.
        unsafe { System.dealloc(ptr, layout) };
    }
}

struct Scope {
    prior: Option<Counts>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        ACTIVE.with(|slot| slot.set(self.prior));
    }
}

pub(crate) fn measure<T>(run: impl FnOnce() -> T) -> (T, Counts) {
    let scope = Scope {
        prior: ACTIVE.with(|slot| slot.replace(Some(Counts::default()))),
    };
    let value = run();
    let counts = ACTIVE.with(|slot| slot.get().unwrap_or_default());
    drop(scope);
    (value, counts)
}
