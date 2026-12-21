//! What "detach" means in a browser tab.
//!
//! The desktop client detaches by exiting. A tab cannot close itself (and
//! should not: the user may want the page back), so on the web the client
//! returns to its landing state instead: the connection is dropped (the page
//! reloads, which closes the socket and leaves the daemon's sessions
//! running) and the next start is the demo with a banner saying how to
//! reconnect, not an automatic reconnect.
//!
//! The browser half is a one-shot `sessionStorage` flag. This module holds
//! the part that does not touch the browser so it is tested natively.

/// `sessionStorage` key set by detach and consumed by the next start.
pub const DETACHED_KEY: &str = "thegn.detached";

/// The landing banner shown after a detach.
pub const DETACHED_BANNER: &str = "Detached — your sessions are still running on the daemon. Reload to reconnect, or open a pairing link (#pair=…&api=…) from `thegn pair`.";

/// Whether this start follows a detach. The flag is one-shot: the caller
/// removes it, so a second reload reconnects.
pub fn landed_after_detach(flag: Option<&str>) -> bool {
    flag == Some("1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_flag_set_by_detach_lands() {
        assert!(landed_after_detach(Some("1")));
        assert!(!landed_after_detach(None));
        assert!(!landed_after_detach(Some("")));
        assert!(!landed_after_detach(Some("0")));
    }

    #[test]
    fn the_banner_says_sessions_survive_and_how_to_return() {
        assert!(DETACHED_BANNER.contains("still running"));
        assert!(DETACHED_BANNER.contains("Reload"));
        assert!(DETACHED_BANNER.contains("pairing link"));
    }
}
