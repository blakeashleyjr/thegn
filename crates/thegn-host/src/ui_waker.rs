//! termwiz's `TerminalWaker` behind the frontend-neutral
//! [`thegn_ui_core::Waker`] seam, so producers that take the trait can wake the
//! TUI loop and a graphical client's loop alike.

use std::sync::Arc;

use termwiz::terminal::TerminalWaker;

/// The TUI's loop waker as a [`thegn_ui_core::Waker`].
#[derive(Clone)]
pub struct TermWaker(pub TerminalWaker);

/// Share the TUI adapter through the frontend-neutral producer boundary.
pub(crate) fn shared(waker: TerminalWaker) -> Arc<dyn thegn_ui_core::Waker> {
    Arc::new(TermWaker(waker))
}

impl thegn_ui_core::Waker for TermWaker {
    fn wake(&self) {
        // A failed pulse (loop gone, pipe closed) is not actionable by the
        // producer; the trait is best-effort by contract.
        if let Err(err) = self.0.wake() {
            tracing::trace!(target: "thegn::wake", %err, "terminal wake failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_ui_waker<T: thegn_ui_core::Waker + Clone + 'static>() {}

    #[test]
    fn terminal_waker_implements_the_shared_waker_trait() {
        is_ui_waker::<TermWaker>();
        // And it boxes as the trait object producers will hold.
        fn boxed(w: TermWaker) -> Box<dyn thegn_ui_core::Waker> {
            Box::new(w)
        }
        assert_eq!(std::mem::size_of_val(&boxed), 0);
    }
}
