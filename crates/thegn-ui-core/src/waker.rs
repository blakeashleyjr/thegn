//! The wake seam between off-thread producers and a frontend's event loop.
//!
//! The 0%-idle contract: the loop blocks until woken, and every off-thread
//! producer sends on a channel **and pulses the loop's waker**. The TUI's waker
//! is termwiz's `TerminalWaker` (adapted in `thegn-host`); a graphical client
//! implements this trait over its own event-loop proxy. Producers that take a
//! `&dyn Waker` work under either.

/// Wake the frontend's event loop so it drains its channels.
///
/// Best-effort by contract: a wake that cannot be delivered (the loop is gone,
/// the pipe is full and a wake is already pending) is not an error the
/// producer can act on, so `wake` returns nothing.
pub trait Waker: Send + Sync {
    fn wake(&self);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(AtomicUsize);

    impl Waker for Counting {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn shareable_across_threads<T: Send + Sync + ?Sized>() {}

    #[test]
    fn a_shared_dyn_waker_reaches_the_implementation() {
        // The trait object itself is Send + Sync, so a producer thread can own
        // an `Arc<dyn Waker>` without knowing which frontend is behind it.
        shareable_across_threads::<dyn Waker>();
        let counter = Arc::new(Counting(AtomicUsize::new(0)));
        let waker: Arc<dyn Waker> = counter.clone();
        waker.wake();
        waker.wake();
        assert_eq!(counter.0.load(Ordering::Relaxed), 2);
    }
}
