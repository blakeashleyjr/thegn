//! Local classification of the Vercel API token (access token vs OIDC). No
//! verification and no refresh: thegn has nothing to refresh an OIDC token
//! with, so a near-expiry OIDC token is refused with a pointer to an access
//! token. Nothing here returns or logs token text.

/// What kind of token the configured Vercel credential is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Access,
    Oidc { exp_s: Option<i64> },
}

/// Classify a token by shape (JWT payload `exp`, unverified).
pub fn classify(token: &str) -> TokenKind {
    let parts: Vec<&str> = token.trim().split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return TokenKind::Access;
    }
    let header_ok = b64url_decode(parts[0])
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .is_some_and(|v| v.get("alg").is_some());
    if !header_ok {
        return TokenKind::Access;
    }
    let exp_s = b64url_decode(parts[1])
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("exp").and_then(numeric_date));
    TokenKind::Oidc { exp_s }
}

/// A JWT `NumericDate` as whole seconds. RFC 7519 §2 allows a non-integer
/// value, so a fractional `exp` is floored rather than read as unknown (which
/// would refuse a still-valid token as "expired or expiring"). Values outside
/// the `i64` range are unknown.
fn numeric_date(v: &serde_json::Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    let f = v.as_f64()?.floor();
    // `i64::MAX as f64` rounds up to 2^63, which is itself out of range. The
    // lower bound is exclusive for the same reason: serde_json parses an
    // integer below `i64::MIN` as an `f64` that rounds to exactly -2^63, so a
    // float equal to it is ambiguous and read as unknown. The exact integer
    // `i64::MIN` already returned through `as_i64` above.
    (f.is_finite() && f > i64::MIN as f64 && f < i64::MAX as f64).then_some(f as i64)
}

/// base64url (no padding required; trailing `=` tolerated). `None` on any
/// invalid character or impossible length.
fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// An OIDC token with less than this left is refused.
pub const OIDC_MIN_REMAINING_S: i64 = 300;

/// `Some(msg)` when the token is OIDC and its expiry is unknown or within
/// [`OIDC_MIN_REMAINING_S`] of `now_s`.
pub fn oidc_refusal(kind: TokenKind, now_s: i64) -> Option<String> {
    match kind {
        TokenKind::Access => None,
        TokenKind::Oidc { exp_s } => match exp_s {
            Some(exp) if exp.saturating_sub(now_s) >= OIDC_MIN_REMAINING_S => None,
            _ => Some(
                "the Vercel OIDC token is expired or expiring; thegn does not refresh OIDC \
                 tokens; use a Vercel access token"
                    .to_string(),
            ),
        },
    }
}

/// A short description for doctor (`access token`, `OIDC, expires in 3h`).
pub fn describe(kind: TokenKind, now_s: i64) -> String {
    match kind {
        TokenKind::Access => "access token".to_string(),
        TokenKind::Oidc { exp_s: None } => "OIDC, expiry unknown".to_string(),
        TokenKind::Oidc { exp_s: Some(exp) } => {
            let left = exp.saturating_sub(now_s);
            if left <= 0 {
                "OIDC, expired".to_string()
            } else if left < 60 {
                "OIDC, expires in under 1m".to_string()
            } else if left >= 3600 {
                format!("OIDC, expires in {}h", left / 3600)
            } else {
                format!("OIDC, expires in {}m", left / 60)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(b: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut s = String::new();
        for ch in b.chunks(3) {
            let n = ch.iter().fold(0u32, |a, x| (a << 8) | u32::from(*x)) << (8 * (3 - ch.len()));
            for i in 0..=ch.len() {
                s.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        s
    }

    fn jwt(payload: &str) -> String {
        format!(
            "{}.{}.sig",
            enc(br#"{"alg":"RS256"}"#),
            enc(payload.as_bytes())
        )
    }

    #[test]
    fn jwt_with_exp() {
        assert_eq!(
            classify(&jwt(r#"{"exp":1234}"#)),
            TokenKind::Oidc { exp_s: Some(1234) }
        );
    }

    #[test]
    fn jwt_without_exp_or_bad_exp() {
        assert_eq!(
            classify(&jwt(r#"{"sub":"x"}"#)),
            TokenKind::Oidc { exp_s: None }
        );
        assert_eq!(
            classify(&jwt(r#"{"exp":"soon"}"#)),
            TokenKind::Oidc { exp_s: None }
        );
        assert_eq!(
            classify(&jwt(r#"{"exp":99999999999999999999}"#)),
            TokenKind::Oidc { exp_s: None }
        );
        assert_eq!(classify(&jwt("not json")), TokenKind::Oidc { exp_s: None });
    }

    /// Regression: RFC 7519 lets `exp` be a non-integer NumericDate; reading
    /// it with `as_i64` alone made a valid token "expiry unknown", which
    /// `oidc_refusal` refuses as expired.
    #[test]
    fn fractional_exp_is_floored_not_unknown() {
        let k = classify(&jwt(r#"{"exp":1234.9}"#));
        assert_eq!(k, TokenKind::Oidc { exp_s: Some(1234) });
        assert!(oidc_refusal(k, 1234 - OIDC_MIN_REMAINING_S).is_none());
        assert_eq!(
            classify(&jwt(r#"{"exp":-0.5}"#)),
            TokenKind::Oidc { exp_s: Some(-1) }
        );
        assert_eq!(
            classify(&jwt(r#"{"exp":1e300}"#)),
            TokenKind::Oidc { exp_s: None }
        );
    }

    /// Regression: an integer just below `i64::MIN` parses as an `f64` that
    /// rounds to -2^63; it must stay unknown, while the exact minimum is kept.
    #[test]
    fn lower_bound_out_of_range_is_unknown() {
        assert_eq!(
            classify(&jwt(r#"{"exp":-9223372036854775809}"#)),
            TokenKind::Oidc { exp_s: None }
        );
        let k = classify(&jwt(r#"{"exp":-9223372036854775808}"#));
        assert_eq!(
            k,
            TokenKind::Oidc {
                exp_s: Some(i64::MIN)
            }
        );
        assert!(oidc_refusal(k, 0).is_some());
    }

    #[test]
    fn non_jwt_is_access() {
        assert_eq!(classify("abcDEF123"), TokenKind::Access);
        assert_eq!(classify("a.b.c.d"), TokenKind::Access);
        assert_eq!(classify("a..c"), TokenKind::Access);
        assert_eq!(classify("a$b.c.d"), TokenKind::Access);
        assert_eq!(classify("a.b"), TokenKind::Access);
        // header without alg
        let t = format!("{}.{}.s", enc(br#"{"typ":"JWT"}"#), enc(br#"{"exp":1}"#));
        assert_eq!(classify(&t), TokenKind::Access);
        // malformed base64 header (length % 4 == 1)
        assert_eq!(classify("abcde.abcd.abcd"), TokenKind::Access);
        // header not JSON
        let t = format!("{}.{}.s", enc(b"hello"), enc(br#"{"exp":1}"#));
        assert_eq!(classify(&t), TokenKind::Access);
    }

    #[test]
    fn refusal_rules() {
        assert!(oidc_refusal(TokenKind::Access, 0).is_none());
        let k = |e| TokenKind::Oidc { exp_s: e };
        assert!(oidc_refusal(k(Some(10_000)), 0).is_none());
        assert!(oidc_refusal(k(Some(OIDC_MIN_REMAINING_S)), 0).is_none());
        assert!(oidc_refusal(k(Some(OIDC_MIN_REMAINING_S - 1)), 0).is_some());
        assert!(oidc_refusal(k(Some(-5)), 0).is_some());
        assert!(oidc_refusal(k(None), 0).is_some());
        assert!(oidc_refusal(k(Some(i64::MIN)), 1).is_some());
    }

    #[test]
    fn describe_text() {
        assert_eq!(describe(TokenKind::Access, 0), "access token");
        let k = |e| TokenKind::Oidc { exp_s: e };
        assert_eq!(describe(k(Some(3 * 3600 + 5)), 0), "OIDC, expires in 3h");
        assert_eq!(describe(k(Some(600)), 0), "OIDC, expires in 10m");
        assert_eq!(describe(k(Some(1)), 0), "OIDC, expires in under 1m");
        assert_eq!(describe(k(Some(59)), 0), "OIDC, expires in under 1m");
        assert_eq!(describe(k(Some(60)), 0), "OIDC, expires in 1m");
        assert_eq!(describe(k(Some(5)), 10), "OIDC, expired");
        assert_eq!(describe(k(None), 0), "OIDC, expiry unknown");
        assert_eq!(describe(k(Some(i64::MIN)), 1), "OIDC, expired");
    }
}
