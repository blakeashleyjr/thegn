//! Per-connection "has passed credential auth" flag (THE-4101).
//!
//! Always compiled so the HTTP layer can promote a connection without
//! depending on the `iroh` feature; only the Iroh listener waits on it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once any request on a transport connection passes credential auth.
#[derive(Clone, Default)]
pub(super) struct IrohPromotion(Arc<PromotionInner>);

#[derive(Default)]
struct PromotionInner {
    promoted: AtomicBool,
    #[cfg(feature = "iroh")]
    notify: tokio::sync::Notify,
}

impl IrohPromotion {
    pub(super) fn promote(&self) {
        let was_promoted = self.0.promoted.swap(true, Ordering::AcqRel);
        #[cfg(feature = "iroh")]
        if !was_promoted {
            self.0.notify.notify_one();
        }
        #[cfg(not(feature = "iroh"))]
        let _ = was_promoted;
    }

    #[cfg(feature = "iroh")]
    fn is_promoted(&self) -> bool {
        self.0.promoted.load(Ordering::Acquire)
    }

    /// Resolves once promoted. `notify_one` stores a permit, so a promotion
    /// that lands before this is polled is not lost; there is one waiter.
    #[cfg(feature = "iroh")]
    pub(super) async fn promoted(&self) {
        while !self.is_promoted() {
            self.0.notify.notified().await;
        }
    }
}
