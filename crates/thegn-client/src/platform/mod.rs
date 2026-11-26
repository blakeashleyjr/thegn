//! Platform transports. The `cfg(target_arch)` selection lives here; the only
//! other one gates `http.rs`'s byte-stream framing, which the browser (fetch)
//! never needs.

// The browser flow's pure half (origins, tickets, pairing, the pairing-link
// fragment). Every target compiles it: natively it is unit tested, and
// `pair_via` works over any transport.
mod browser;
pub use browser::{
    PAIR_PATH, PairedToken, PairingLink, TICKET_SUBPROTOCOL_PREFIX, WS_SUBPROTOCOL, WS_TICKET_PATH,
    WebOrigin, WsTicket, pair_request, pair_via, parse_pair_response, parse_ws_ticket,
    ticket_subprotocols, ws_ticket_request,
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

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub use native::{
    NativeTransport, PLAINTEXT_REFUSED, client_id_prefix, default_transport,
    default_transport_with, jitter_unit, monotonic_ms,
};

#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(target_arch = "wasm32")]
pub use web::{
    WebTransport, client_id_prefix, default_transport, default_transport_with, jitter_unit,
    monotonic_ms, pair,
};
