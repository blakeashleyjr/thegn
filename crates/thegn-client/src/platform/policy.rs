//! Decisions a browser app must get right before it trusts a link or a 401,
//! as pure functions so each rule has a table-driven test.
//!
//! - [`decide_pairing`]: may a `#pair=<code>&api=<origin>` link be redeemed
//!   without asking? Redeeming sends the code to `<origin>`, makes that origin
//!   the remembered default, and from then on types the user's keystrokes into
//!   whatever it serves, so an origin the user never chose needs an explicit
//!   confirmation that shows it in full.
//! - [`classify_auth_failure`]: a 401 means "this token is revoked" or "this
//!   token is waiting for an operator". Only the first may discard the token.

use thegn_proto::control_error::ControlErrorCode;

use super::browser::WebOrigin;
use crate::error::ClientError;

/// Why a pairing link is accepted without a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProceedReason {
    /// The link names the origin this browser already remembers.
    Remembered,
    /// The link names the origin that served the page (or names none).
    PageOrigin,
    /// A loopback daemon, offered by a page that is itself on loopback.
    Loopback,
}

/// Something about the origin the user should weigh before confirming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairWarning {
    /// Plain `http` to a non-loopback host: the token and every keystroke
    /// would cross the network in clear.
    Plaintext,
    /// The page is `https` and the daemon is not: a downgrade.
    Downgrade,
    /// A port other than the scheme's default on a non-loopback host.
    UnusualPort,
    /// A host label that starts with `xn--`: an internationalised name,
    /// which can imitate another one.
    Punycode,
}

impl PairWarning {
    /// One line for the prompt.
    pub fn label(self) -> &'static str {
        match self {
            Self::Plaintext => "not encrypted (http)",
            Self::Downgrade => "this page is https but the daemon is not",
            Self::UnusualPort => "unusual port",
            Self::Punycode => "internationalised name (check the spelling)",
        }
    }
}

/// What the user must confirm: the full origin, verbatim, and its warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairPrompt {
    /// `scheme://host[:port]`, lower-case ASCII, exactly what will be
    /// contacted.
    pub origin: String,
    pub warnings: Vec<PairWarning>,
}

/// The outcome of [`decide_pairing`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairDecision {
    /// Redeem the code now.
    Proceed(ProceedReason),
    /// Ask first. The default answer is cancel.
    Confirm(PairPrompt),
}

/// Decide whether a pairing link to `target` may be redeemed without a
/// prompt. `page` is the origin that served the app (`None` when it is not an
/// http(s) origin); `remembered` is the origin this browser last paired with.
///
/// Order matters: an exact match with what the user already chose wins; a
/// loopback daemon is waved through only for a page on loopback, because a
/// hosted page that points the user at `localhost` is still steering them.
pub fn decide_pairing(
    page: Option<&WebOrigin>,
    remembered: Option<&WebOrigin>,
    target: &WebOrigin,
) -> PairDecision {
    if remembered == Some(target) {
        return PairDecision::Proceed(ProceedReason::Remembered);
    }
    if page == Some(target) {
        return PairDecision::Proceed(ProceedReason::PageOrigin);
    }
    if target.is_loopback() && page.is_some_and(WebOrigin::is_loopback) {
        return PairDecision::Proceed(ProceedReason::Loopback);
    }
    let mut warnings = Vec::new();
    if !target.secure() && !target.is_loopback() {
        warnings.push(PairWarning::Plaintext);
    }
    if !target.secure() && page.is_some_and(WebOrigin::secure) {
        warnings.push(PairWarning::Downgrade);
    }
    let default_port = if target.secure() { 443 } else { 80 };
    if !target.is_loopback() && target.port().is_some_and(|p| p != default_port) {
        warnings.push(PairWarning::UnusualPort);
    }
    let host = target.host();
    if host.split('.').any(|label| label.starts_with("xn--")) {
        warnings.push(PairWarning::Punycode);
    }
    PairDecision::Confirm(PairPrompt {
        origin: target.origin(),
        warnings,
    })
}

/// How the daemon stands toward a token this client holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenStanding {
    /// Redeemed under `require_approval` and not yet seen working: the
    /// daemon answers 401 until an operator approves it.
    AwaitingApproval,
    /// Approved at redemption, or already seen to work.
    Approved,
}

/// What a failed request says about the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthVerdict {
    /// Definitely refused: revoked, expired or unknown. Discard the token.
    Rejected,
    /// Parked until an operator approves it. Keep the token and retry.
    AwaitingApproval,
}

/// The stable error code a daemon may use for a parked token. Today's daemon
/// answers `unauthorized` for both a parked and a revoked token, so
/// [`TokenStanding`] carries what the 401 alone cannot; once a daemon sends
/// this code the answer no longer depends on it.
pub const PENDING_APPROVAL_CODE: &str = "pending_approval";

/// Classify a failed request. `None` means the failure says nothing about the
/// token (a transport error, a 5xx, a 401 from a proxy that is not the
/// daemon's error envelope): never discard a token over it.
///
/// Decided on the stable error `code`, not the status alone.
pub fn classify_auth_failure(err: &ClientError, standing: TokenStanding) -> Option<AuthVerdict> {
    let ClientError::Http {
        status,
        code: Some(code),
        ..
    } = err
    else {
        return None;
    };
    if code == PENDING_APPROVAL_CODE {
        return Some(AuthVerdict::AwaitingApproval);
    }
    if *status == 401 && code == ControlErrorCode::Unauthorized.as_str() {
        return Some(match standing {
            TokenStanding::AwaitingApproval => AuthVerdict::AwaitingApproval,
            TokenStanding::Approved => AuthVerdict::Rejected,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(s: &str) -> WebOrigin {
        WebOrigin::parse(s).unwrap()
    }

    fn decide(page: &str, remembered: Option<&str>, target: &str) -> PairDecision {
        decide_pairing(
            WebOrigin::parse(page).ok().as_ref(),
            remembered.map(o).as_ref(),
            &o(target),
        )
    }

    fn confirm(d: PairDecision) -> PairPrompt {
        match d {
            PairDecision::Confirm(p) => p,
            other => panic!("expected a prompt, got {other:?}"),
        }
    }

    #[test]
    fn the_remembered_origin_and_the_page_origin_proceed() {
        assert_eq!(
            decide(
                "https://gui.example",
                Some("https://d.example:8484"),
                "https://d.example:8484"
            ),
            PairDecision::Proceed(ProceedReason::Remembered)
        );
        // Case and a trailing slash are normalised away by the parser.
        assert_eq!(
            decide(
                "https://gui.example",
                Some("https://D.example:8484/"),
                "https://d.example:8484"
            ),
            PairDecision::Proceed(ProceedReason::Remembered)
        );
        assert_eq!(
            decide("https://d.example", None, "https://d.example"),
            PairDecision::Proceed(ProceedReason::PageOrigin)
        );
        // Same host, other port or scheme: a different origin.
        confirm(decide("https://d.example", None, "https://d.example:8443"));
        confirm(decide("https://d.example", None, "http://d.example"));
    }

    #[test]
    fn loopback_is_accepted_only_from_a_loopback_page() {
        assert_eq!(
            decide("http://127.0.0.1:8090", None, "http://127.0.0.1:5390"),
            PairDecision::Proceed(ProceedReason::Loopback)
        );
        assert_eq!(
            decide("http://localhost:3000", None, "http://[::1]:5390"),
            PairDecision::Proceed(ProceedReason::Loopback)
        );
        // A hosted page pointing at loopback is still steering the user.
        let p = confirm(decide("https://gui.example", None, "http://127.0.0.1:5390"));
        assert_eq!(p.origin, "http://127.0.0.1:5390");
        assert!(p.warnings.contains(&PairWarning::Downgrade));
        assert!(
            !p.warnings.contains(&PairWarning::Plaintext),
            "loopback is not plaintext-on-the-wire"
        );
        // A page that is not an http(s) origin at all (file://, null).
        confirm(decide("null", None, "http://127.0.0.1:5390"));
        // Loopback page, remote daemon.
        confirm(decide("http://127.0.0.1:8090", None, "https://d.example"));
    }

    #[test]
    fn a_new_remote_origin_is_confirmed_with_its_full_origin() {
        let p = confirm(decide(
            "https://gui.example",
            Some("https://home.example"),
            "https://evil.example",
        ));
        assert_eq!(p.origin, "https://evil.example");
        assert!(p.warnings.is_empty(), "{:?}", p.warnings);
        // No remembered origin at all (first run).
        assert_eq!(
            confirm(decide("https://gui.example", None, "https://d.example")).origin,
            "https://d.example"
        );
    }

    #[test]
    fn downgrades_plaintext_and_odd_ports_are_flagged() {
        let p = confirm(decide("https://gui.example", None, "http://d.example:8080"));
        assert_eq!(
            p.warnings,
            [
                PairWarning::Plaintext,
                PairWarning::Downgrade,
                PairWarning::UnusualPort
            ]
        );
        // https default port is not unusual; a custom one is.
        assert!(
            confirm(decide("https://g.example", None, "https://d.example:443"))
                .warnings
                .is_empty()
        );
        assert_eq!(
            confirm(decide("https://g.example", None, "https://d.example:8443")).warnings,
            [PairWarning::UnusualPort]
        );
        // Plain http from an http page: plaintext, not a downgrade.
        assert_eq!(
            confirm(decide("http://g.example", None, "http://d.example")).warnings,
            [PairWarning::Plaintext]
        );
    }

    #[test]
    fn userinfo_tricks_never_reach_the_decision() {
        // `https://gui.example@evil.example` would display as the brand and
        // connect to evil; the parser refuses credentials, so there is no
        // origin to decide on.
        for s in [
            "https://gui.example@evil.example",
            "https://gui.example:pw@evil.example",
            "https://evil.example\\@gui.example",
            "https://gui.example#@evil.example",
        ] {
            assert!(WebOrigin::parse(s).is_err(), "{s}");
        }
        // A lookalike that does parse is shown in full, never abbreviated.
        let p = confirm(decide(
            "https://gui.example",
            None,
            "https://gui.example.evil.example",
        ));
        assert_eq!(p.origin, "https://gui.example.evil.example");
    }

    #[test]
    fn idn_lookalikes_are_ascii_punycode_with_a_warning() {
        // The Unicode spelling is refused outright; the punycode spelling is
        // accepted, shown verbatim in ASCII, and flagged.
        assert!(WebOrigin::parse("https://p\u{0430}ypal.example").is_err());
        let p = confirm(decide(
            "https://gui.example",
            None,
            "https://xn--pypal-4ve.example",
        ));
        assert_eq!(p.origin, "https://xn--pypal-4ve.example");
        assert!(p.origin.is_ascii());
        assert_eq!(p.warnings, [PairWarning::Punycode]);
        assert!(!PairWarning::Punycode.label().is_empty());
    }

    fn http(status: u16, code: Option<&str>) -> ClientError {
        ClientError::Http {
            status,
            code: code.map(str::to_owned),
            message: "x".into(),
        }
    }

    #[test]
    fn a_parked_token_is_kept_and_a_revoked_one_is_discarded() {
        use AuthVerdict::{AwaitingApproval as Wait, Rejected};
        use TokenStanding::{Approved, AwaitingApproval as Parked};
        let unauthorized = http(401, Some("unauthorized"));
        assert_eq!(classify_auth_failure(&unauthorized, Parked), Some(Wait));
        assert_eq!(
            classify_auth_failure(&unauthorized, Approved),
            Some(Rejected)
        );
        // A daemon that names the parked state says so whatever we believed.
        for standing in [Parked, Approved] {
            assert_eq!(
                classify_auth_failure(&http(401, Some(PENDING_APPROVAL_CODE)), standing),
                Some(Wait)
            );
        }
    }

    #[test]
    fn failures_that_say_nothing_about_the_token_never_discard_it() {
        for standing in [TokenStanding::Approved, TokenStanding::AwaitingApproval] {
            for err in [
                // A 401 that is not the daemon's envelope (a proxy, a CDN).
                http(401, None),
                http(401, Some("something_else")),
                // The right code on the wrong status.
                http(500, Some("unauthorized")),
                http(403, Some("no_scope")),
                http(404, Some("not_found")),
                http(502, None),
                ClientError::Connect("refused".into()),
                ClientError::Transport("reset".into()),
                ClientError::Closed,
            ] {
                assert_eq!(classify_auth_failure(&err, standing), None, "{err:?}");
            }
        }
    }
}
