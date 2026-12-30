//! Platform transports. The `cfg(target_arch)` selection lives here; the only
//! other one gates `http.rs`'s byte-stream framing, which the browser (fetch)
//! never needs.

// The browser flow's pure half (origins, tickets, pairing, the pairing-link
// fragment). Every target compiles it: natively it is unit tested, and
// `pair_via` works over any transport.
mod browser;
pub use browser::{
    PAIR_PATH, PairedDevicePolicy, PairedToken, PairingLink, TICKET_SUBPROTOCOL_PREFIX,
    WS_SUBPROTOCOL, WS_TICKET_PATH, WebOrigin, WsTicket, pair_request, pair_via,
    parse_pair_response, parse_ws_ticket, ticket_subprotocols, ws_ticket_request,
};

// Pure guards and decisions the transports and the app share (see each
// module's docs); compiled everywhere so they are unit tested natively.
mod guard;
pub use guard::check_bearer_token;
#[cfg(any(test, target_arch = "wasm32"))]
pub use guard::{BodyBudget, MAX_QUEUED_BYTES, MAX_QUEUED_MESSAGES, QueueBudget};
mod policy;
pub use policy::{
    AuthVerdict, PENDING_APPROVAL_CODE, PairDecision, PairPrompt, PairWarning, ProceedReason,
    TokenStanding, classify_auth_failure, decide_pairing,
};

// Reconnect health accounting, public so a frontend that drives its own
// retry loop (and `LiveStream`) shares one rule for forgiving failures.
pub use crate::backoff::{AttemptCounter, HEALTHY_AFTER};

#[cfg(unix)]
mod unix_peer;

/// A manual clock for this crate's own unit tests. `monotonic_ms` reads the
/// real clock at millisecond granularity, so a test that scripts the transport's
/// `sleep` races it: if a millisecond boundary passes between a
/// failure and the next poll, the reconnect delay has "already elapsed" and the
/// scripted sleep is never taken. A test that needs exactness calls `freeze`:
/// on that thread time then stands still until the scripted `sleep` calls
/// `advance`. `suspend` models a lid close: [`input_clock_ms`] jumps while
/// `monotonic_ms` does not. Without a freeze nothing changes, and none of this
/// exists in a non-test build, so the production clock is untouched.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod test_clock {
    use std::cell::Cell;
    use std::time::Duration;

    thread_local! {
        static MANUAL: Cell<Option<u64>> = const { Cell::new(None) };
        static SUSPENDED: Cell<u64> = const { Cell::new(0) };
    }

    /// Restores the real clock for this thread when dropped.
    pub(crate) struct Frozen(());

    impl Drop for Frozen {
        fn drop(&mut self) {
            MANUAL.with(|c| c.set(None));
            SUSPENDED.with(|c| c.set(0));
        }
    }

    /// Stop this thread's `monotonic_ms` at zero.
    pub(crate) fn freeze() -> Frozen {
        MANUAL.with(|c| c.set(Some(0)));
        SUSPENDED.with(|c| c.set(0));
        Frozen(())
    }

    /// Move a frozen clock forward; a no-op on the real one.
    pub(crate) fn advance(by: Duration) {
        MANUAL.with(|c| {
            if let Some(now) = c.get() {
                let ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
                c.set(Some(now.saturating_add(ms)));
            }
        });
    }

    /// Move only the suspend-inclusive clock; a no-op on the real one.
    pub(crate) fn suspend(by: Duration) {
        MANUAL.with(|manual| {
            if manual.get().is_some() {
                let ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
                SUSPENDED.with(|c| c.set(c.get().saturating_add(ms)));
            }
        });
    }

    /// Milliseconds of simulated suspended time.
    pub(super) fn suspended() -> u64 {
        SUSPENDED.with(Cell::get)
    }

    /// The frozen time, when this thread froze it.
    pub(super) fn now() -> Option<u64> {
        MANUAL.with(Cell::get)
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub use native::{
    NativeTransport, PLAINTEXT_REFUSED, client_id_prefix, default_transport,
    default_transport_with, input_clock_ms, jitter_unit, monotonic_ms,
};

// `https://` origins for the native transport (`--features tls`).
#[cfg(all(feature = "tls", not(target_arch = "wasm32")))]
mod tls;
/// Whether [`NativeTransport`] can reach `https://` origins in this build (the
/// `tls` feature). A frontend checks it to refuse one before it opens a window.
#[cfg(not(target_arch = "wasm32"))]
pub const NATIVE_TLS: bool = cfg!(feature = "tls");

// The control API over a persistent Iroh connection (`--features iroh`).
#[cfg(all(feature = "iroh", not(target_arch = "wasm32")))]
pub mod iroh_transport;
#[cfg(all(feature = "iroh", not(target_arch = "wasm32")))]
pub use iroh_transport::{IROH_CONTROL_ALPN, IrohRelay, IrohTransport, iroh_transport};

#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(target_arch = "wasm32")]
pub use web::{
    WebTransport, client_id_prefix, default_transport, default_transport_with, input_clock_ms,
    jitter_unit, monotonic_ms, pair,
};
