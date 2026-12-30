//! The pure half of the browser transport: origin parsing and URL building,
//! the WebSocket-ticket exchange, pairing, and the pairing-link fragment.
//!
//! Compiled on every target so it is unit tested natively; `web.rs` (wasm32
//! only) does the `fetch`/`WebSocket` I/O around it. [`pair_via`] runs over any
//! [`Transport`], so a native client can redeem a code the same way.
//!
//! The server half is `thegn_svc::control::ws_ticket` and `http::pair`.

use serde::{Deserialize, Serialize};
use thegn_proto::control::{TokenKind, parse_token};

use crate::client::Endpoint;
use crate::error::ClientError;
use crate::http::error_for;
use crate::transport::{HttpRequest, HttpResponse, Transport};

/// The non-secret WebSocket subprotocol a browser offers and the daemon
/// echoes (`thegn_svc::control::ws_ticket::WS_SUBPROTOCOL`).
pub const WS_SUBPROTOCOL: &str = "thegn.v1";
/// Prefix of the subprotocol entry that carries a ticket. Never echoed.
pub const TICKET_SUBPROTOCOL_PREFIX: &str = "thegn.ticket.";
/// Where a bearer credential is exchanged for a WebSocket ticket.
pub const WS_TICKET_PATH: &str = "/v1/auth/ws-ticket";
/// Where a pairing code is redeemed for a control token (unauthenticated).
pub const PAIR_PATH: &str = "/v1/pair";

fn bad_origin(input: &str, why: &str) -> ClientError {
    ClientError::Connect(format!("invalid control API origin {input:?}: {why}"))
}

/// A `thegn serve` listener as a web origin: scheme plus `host[:port]`, no
/// path. `http`/`ws` and `https`/`wss` are interchangeable on input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebOrigin {
    secure: bool,
    authority: String,
}

impl WebOrigin {
    /// Parse `http://host:port`, `https://host[:port]` (or the `ws`/`wss`
    /// spellings). A single trailing `/` is accepted; a path, query,
    /// fragment, userinfo or whitespace is refused.
    pub fn parse(input: &str) -> Result<Self, ClientError> {
        let trimmed = input.trim();
        let (scheme, rest) = trimmed
            .split_once("://")
            .ok_or_else(|| bad_origin(input, "expected http://host:port or https://host"))?;
        let secure = match scheme.to_ascii_lowercase().as_str() {
            "http" | "ws" => false,
            "https" | "wss" => true,
            _ => return Err(bad_origin(input, "scheme must be http or https")),
        };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.is_empty() {
            return Err(bad_origin(input, "no host"));
        }
        // An origin is shown to the user and compared as text, so it is ASCII
        // only: an internationalised name must arrive as punycode (`xn--...`),
        // which makes a lookalike visible instead of letting it render as the
        // brand it imitates.
        if !authority.is_ascii() {
            return Err(bad_origin(
                input,
                "non-ASCII host (write an internationalised name as punycode, xn--...)",
            ));
        }
        if authority.chars().any(|c| {
            matches!(c, '/' | '?' | '#' | '@' | '\\') || c.is_whitespace() || c.is_control()
        }) {
            return Err(bad_origin(
                input,
                "an origin is scheme://host[:port] with no path, query or credentials",
            ));
        }
        // A port, when present, must be numeric. `[v6]:port` and bare `[v6]`
        // keep their brackets; an unbracketed IPv6 literal is ambiguous.
        let port = if let Some(rest) = authority.strip_prefix('[') {
            let (_, after) = rest
                .split_once(']')
                .ok_or_else(|| bad_origin(input, "unclosed [ in host"))?;
            match after {
                "" => None,
                _ => Some(
                    after
                        .strip_prefix(':')
                        .ok_or_else(|| bad_origin(input, "junk after ]"))?,
                ),
            }
        } else {
            match authority.split_once(':') {
                Some((_, port)) if port.contains(':') => {
                    return Err(bad_origin(input, "IPv6 hosts need [brackets]"));
                }
                Some((_, port)) => Some(port),
                None => None,
            }
        };
        if let Some(port) = port
            && port.parse::<u16>().is_err()
        {
            return Err(bad_origin(input, "port is not a number"));
        }
        Ok(Self {
            secure,
            authority: authority.to_ascii_lowercase(),
        })
    }

    /// TLS (`https`/`wss`).
    pub fn secure(&self) -> bool {
        self.secure
    }

    /// `host[:port]` exactly as it goes in a URL.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// The host without its port (IPv6 literals keep their brackets).
    pub fn host(&self) -> &str {
        match self.authority.strip_prefix('[') {
            Some(rest) => {
                let end = rest.find(']').map_or(self.authority.len(), |i| i + 2);
                &self.authority[..end]
            }
            None => self.authority.split(':').next().unwrap_or(&self.authority),
        }
    }

    /// The explicit port, when the origin names one.
    pub fn port(&self) -> Option<u16> {
        let rest = &self.authority[self.host().len()..];
        rest.strip_prefix(':').and_then(|p| p.parse().ok())
    }

    /// Whether the host is a loopback literal: `localhost`, an IPv4 address
    /// in `127.0.0.0/8`, or `[::1]`. A name that merely resolves to loopback
    /// is not: that is for the user to confirm.
    pub fn is_loopback(&self) -> bool {
        let host = self.host();
        if host == "localhost" {
            return true;
        }
        if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            return v6
                .parse::<std::net::Ipv6Addr>()
                .is_ok_and(|a| a.is_loopback());
        }
        host.parse::<std::net::Ipv4Addr>()
            .is_ok_and(|a| a.is_loopback())
    }

    /// The normalised origin, `http(s)://host[:port]` — the string a server's
    /// `[serve] cors_origins` must list, and what [`Endpoint::Web`] stores.
    pub fn origin(&self) -> String {
        let scheme = if self.secure { "https" } else { "http" };
        format!("{scheme}://{}", self.authority)
    }

    /// The fetch URL for an API `path` (which starts with `/` and may carry a
    /// query string).
    pub fn http_url(&self, path: &str) -> String {
        format!("{}{path}", self.origin())
    }

    /// The WebSocket URL for an API `path`.
    pub fn ws_url(&self, path: &str) -> String {
        let scheme = if self.secure { "wss" } else { "ws" };
        format!("{scheme}://{}{path}", self.authority)
    }

    /// `host:port` for a raw TCP dial, defaulting the port by scheme.
    #[cfg(any(test, not(target_arch = "wasm32")))]
    pub(crate) fn tcp_addr(&self) -> String {
        let has_port = if self.authority.starts_with('[') {
            !self.authority.ends_with(']')
        } else {
            self.authority.contains(':')
        };
        if has_port {
            self.authority.clone()
        } else {
            format!("{}:{}", self.authority, if self.secure { 443 } else { 80 })
        }
    }
}

impl std::fmt::Display for WebOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.origin())
    }
}

impl Endpoint {
    /// An [`Endpoint::Web`] for `origin` (validated and normalised) with a
    /// control token. Pass an empty token only to call [`pair_via`].
    pub fn web(origin: &str, token: impl Into<String>) -> Result<Self, ClientError> {
        Ok(Self::Web {
            origin: WebOrigin::parse(origin)?.origin(),
            token: token.into(),
        })
    }
}

/// The subprotocol list a browser passes to `new WebSocket(url, protocols)`:
/// `["thegn.v1", "thegn.ticket.<ticket>"]`.
pub fn ticket_subprotocols(ticket: &str) -> [String; 2] {
    [
        WS_SUBPROTOCOL.to_string(),
        format!("{TICKET_SUBPROTOCOL_PREFIX}{ticket}"),
    ]
}

/// A minted single-use WebSocket ticket. Never log it.
#[derive(Clone, PartialEq, Eq)]
pub struct WsTicket {
    pub ticket: String,
    /// The subprotocol list to offer, `thegn.v1` first.
    pub protocols: Vec<String>,
    /// Unix ms after which the daemon refuses it (about 30 s after minting).
    pub expires_at_ms: i64,
}

impl std::fmt::Debug for WsTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsTicket")
            .field("ticket", &"[REDACTED]")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

#[derive(Deserialize)]
struct WsTicketBody {
    ticket: String,
    #[serde(default)]
    protocols: Vec<String>,
    #[serde(default)]
    expires_at: i64,
}

/// `POST /v1/auth/ws-ticket` (authenticated with the bearer token).
pub fn ws_ticket_request() -> HttpRequest {
    HttpRequest {
        method: "POST",
        path: WS_TICKET_PATH.into(),
        body: None,
        timeout: None,
        idempotency_key: None,
    }
}

/// Read a `POST /v1/auth/ws-ticket` response. The protocol list is rebuilt
/// from the ticket unless the daemon's own list is exactly the expected one,
/// so a malformed or hostile list can never put something else on the wire.
pub fn parse_ws_ticket(resp: &HttpResponse) -> Result<WsTicket, ClientError> {
    if !(200..300).contains(&resp.status) {
        return Err(error_for(resp));
    }
    let body: WsTicketBody = serde_json::from_slice(&resp.body)
        .map_err(|e| ClientError::InvalidResponse(format!("websocket ticket: {e}")))?;
    if body.ticket.is_empty()
        || !body
            .ticket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(ClientError::InvalidResponse(
            "websocket ticket is empty or not a subprotocol token".into(),
        ));
    }
    let expected = ticket_subprotocols(&body.ticket);
    let protocols = if body.protocols.as_slice() == expected.as_slice() {
        body.protocols
    } else {
        expected.to_vec()
    };
    Ok(WsTicket {
        ticket: body.ticket,
        protocols,
        expires_at_ms: body.expires_at,
    })
}

/// A redeemed pairing: the long-lived control token and what it grants.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct PairedToken {
    /// The `tgc1_…` bearer token. Store it like a password.
    pub token: String,
    #[serde(default)]
    pub pairing_id: String,
    /// Comma-separated scopes (`read`, `write`, …).
    #[serde(default)]
    pub scopes: String,
    /// `false` while the token awaits an operator's approval; requests fail
    /// with `unauthorized` until then. A phone pairing always starts that way,
    /// other pairings only under the daemon's `require_approval`.
    #[serde(default = "approved_default")]
    pub approved: bool,
    /// The kind of device the code was issued for (`phone`), when it was.
    #[serde(default)]
    pub device_kind: Option<String>,
    /// What a device pairing may reach; `None` when the pairing has no policy.
    #[serde(default)]
    pub device_policy: Option<PairedDevicePolicy>,
}

/// The device policy summary in a pairing reply.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PairedDevicePolicy {
    /// The capability ids the device may call.
    pub capability_ids: Vec<String>,
    /// How many worktrees the device may reach.
    pub worktree_count: usize,
}

fn approved_default() -> bool {
    true
}

impl std::fmt::Debug for PairedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairedToken")
            .field("token", &"[REDACTED]")
            .field("pairing_id", &self.pairing_id)
            .field("scopes", &self.scopes)
            .field("approved", &self.approved)
            .field("device_kind", &self.device_kind)
            .field("device_policy", &self.device_policy)
            .finish()
    }
}

#[derive(Serialize)]
struct PairBody<'a> {
    code: &'a str,
    label: &'a str,
}

/// `POST /v1/pair` with `{code, label}`. Refuses anything that is not a
/// well-formed `tgp1_` pairing code before it leaves the client — in
/// particular a control token pasted by mistake.
pub fn pair_request(code: &str, label: &str) -> Result<HttpRequest, ClientError> {
    match parse_token(code.trim()) {
        Some((TokenKind::PairingCode, _)) => {}
        _ => {
            return Err(ClientError::InvalidResponse(
                "not a thegn pairing code (expected tgp1_…)".into(),
            ));
        }
    }
    let body = serde_json::to_vec(&PairBody {
        code: code.trim(),
        label,
    })
    .map_err(|e| ClientError::InvalidResponse(format!("pairing request: {e}")))?;
    Ok(HttpRequest {
        method: "POST",
        path: PAIR_PATH.into(),
        body: Some(body),
        timeout: None,
        idempotency_key: None,
    })
}

/// Read a `POST /v1/pair` response.
pub fn parse_pair_response(resp: &HttpResponse) -> Result<PairedToken, ClientError> {
    if !(200..300).contains(&resp.status) {
        return Err(error_for(resp));
    }
    let paired: PairedToken = serde_json::from_slice(&resp.body)
        .map_err(|e| ClientError::InvalidResponse(format!("pairing response: {e}")))?;
    match parse_token(&paired.token) {
        Some((TokenKind::Control, _)) => Ok(paired),
        _ => Err(ClientError::InvalidResponse(
            "pairing response carried no control token".into(),
        )),
    }
}

/// Redeem a single-use pairing `code` over `transport` (whose endpoint should
/// carry an empty token — the code is the credential) and return the control
/// token. `label` names the device in `thegn pair list`.
pub async fn pair_via(
    transport: &dyn Transport,
    code: &str,
    label: &str,
) -> Result<PairedToken, ClientError> {
    let resp = transport.request(pair_request(code, label)?).await?;
    parse_pair_response(&resp)
}

/// What a pairing link's URL fragment carries:
/// `#pair=<tgp1_code>&api=<http(s)://host:port>`. The daemon's own `/pair`
/// page uses `#t=<code>`, which is accepted too. Codes ride in the fragment
/// because a fragment never reaches a server log.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingLink {
    pub code: String,
    /// The control API origin, when the link names one. `None` means "the
    /// origin that served this page".
    pub api: Option<WebOrigin>,
}

impl std::fmt::Debug for PairingLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingLink")
            .field("code", &"[REDACTED]")
            .field("api", &self.api)
            .finish()
    }
}

impl PairingLink {
    /// Parse `location.hash` (with or without the leading `#`). `None` when
    /// it holds no well-formed pairing code or names an invalid origin.
    /// Unknown keys are ignored so an app can add its own.
    pub fn from_fragment(hash: &str) -> Option<Self> {
        let mut code = None;
        let mut api = None;
        for pair in hash.trim_start_matches('#').split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = percent_decode(value)?;
            match key {
                "pair" | "t" if code.is_none() => {
                    if !matches!(parse_token(&value), Some((TokenKind::PairingCode, _))) {
                        return None;
                    }
                    code = Some(value);
                }
                "api" if api.is_none() => api = Some(WebOrigin::parse(&value).ok()?),
                _ => {}
            }
        }
        Some(Self { code: code?, api })
    }
}

/// Decode `%XX` escapes (and `+` as a space). `None` on a broken escape or
/// non-UTF-8 result.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = s.get(i + 1..i + 3)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "2d7c7866";
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn code() -> String {
        format!("tgp1_{ID}_{SECRET}")
    }

    fn ok(body: &str) -> HttpResponse {
        HttpResponse {
            status: 200,
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn origins_parse_normalise_and_build_urls() {
        let o = WebOrigin::parse("HTTP://127.0.0.1:8484/").unwrap();
        assert!(!o.secure());
        assert_eq!(o.origin(), "http://127.0.0.1:8484");
        assert_eq!(
            o.http_url("/v1/sessions"),
            "http://127.0.0.1:8484/v1/sessions"
        );
        assert_eq!(
            o.ws_url("/v1/sessions/a/attach?rows=1"),
            "ws://127.0.0.1:8484/v1/sessions/a/attach?rows=1"
        );
        assert_eq!(o.tcp_addr(), "127.0.0.1:8484");

        let o = WebOrigin::parse("wss://Thegn.Example").unwrap();
        assert!(o.secure());
        assert_eq!(o.origin(), "https://thegn.example");
        assert_eq!(o.ws_url("/v1/events"), "wss://thegn.example/v1/events");
        assert_eq!(o.tcp_addr(), "thegn.example:443");

        let o = WebOrigin::parse("http://[::1]:9000").unwrap();
        assert_eq!(o.authority(), "[::1]:9000");
        assert_eq!(
            WebOrigin::parse("http://[::1]").unwrap().tcp_addr(),
            "[::1]:80"
        );
        assert_eq!(o.to_string(), "http://[::1]:9000");
    }

    #[test]
    fn origins_refuse_paths_credentials_and_junk() {
        for bad in [
            "127.0.0.1:8484",
            "ftp://h",
            // Non-ASCII hosts (IDN lookalikes) must arrive as punycode.
            "https://ex\u{0430}mple.com",
            "https://ex\u{200b}ample.com",
            "http://",
            "http:///",
            "http://h/v1",
            "http://h?x=1",
            "http://h#frag",
            "http://user:pw@h",
            "http://h:port",
            "http://h :1",
            "http://::1:80",
            "http://[::1",
            "http://[::1]x",
        ] {
            assert!(
                matches!(WebOrigin::parse(bad), Err(ClientError::Connect(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn host_port_and_loopback_classification() {
        let o = |s: &str| WebOrigin::parse(s).unwrap();
        assert_eq!(
            (
                o("http://127.0.0.1:8484").host(),
                o("http://127.0.0.1:8484").port()
            ),
            ("127.0.0.1", Some(8484))
        );
        assert_eq!(
            (
                o("https://Thegn.Example").host(),
                o("https://thegn.example").port()
            ),
            ("thegn.example", None)
        );
        assert_eq!(
            (o("http://[::1]:9").host(), o("http://[::1]:9").port()),
            ("[::1]", Some(9))
        );
        assert_eq!(
            (o("http://[::1]").host(), o("http://[::1]").port()),
            ("[::1]", None)
        );
        for yes in [
            "http://localhost",
            "http://LOCALHOST:5390",
            "http://127.0.0.1:1",
            "http://127.9.9.9",
            "http://[::1]:80",
        ] {
            assert!(o(yes).is_loopback(), "{yes}");
        }
        for no in [
            "http://127.0.0.1.evil.example",
            "http://localhost.evil.example",
            "http://evil-localhost",
            "http://128.0.0.1",
            "http://127.1",
            "http://[::2]",
            "http://[::ffff:127.0.0.1]",
            "http://0.0.0.0",
            "https://xn--80ak6aa92e.com",
        ] {
            assert!(!o(no).is_loopback(), "{no}");
        }
    }

    #[test]
    fn web_endpoint_stores_the_normalised_origin_and_redacts_the_token() {
        let ep = Endpoint::web("http://127.0.0.1:8484/", "tgc1_secret").unwrap();
        assert_eq!(
            ep,
            Endpoint::Web {
                origin: "http://127.0.0.1:8484".into(),
                token: "tgc1_secret".into()
            }
        );
        let dbg = format!("{ep:?}");
        assert!(
            dbg.contains("127.0.0.1:8484") && !dbg.contains("secret"),
            "{dbg}"
        );
        assert!(Endpoint::web("nope", "").is_err());
    }

    #[test]
    fn ticket_subprotocols_put_the_plain_protocol_first() {
        assert_eq!(
            ticket_subprotocols("tgw1_ab_cd"),
            [
                "thegn.v1".to_string(),
                "thegn.ticket.tgw1_ab_cd".to_string()
            ]
        );
        assert_eq!(ws_ticket_request().path, "/v1/auth/ws-ticket");
        assert_eq!(ws_ticket_request().method, "POST");
    }

    #[test]
    fn ticket_responses_parse_and_never_trust_a_foreign_protocol_list() {
        let t = parse_ws_ticket(&ok(
            r#"{"ticket":"tgw1_aa_bb","protocols":["thegn.v1","thegn.ticket.tgw1_aa_bb"],"expires_at":5}"#,
        ))
        .unwrap();
        assert_eq!(t.ticket, "tgw1_aa_bb");
        assert_eq!(t.protocols, ticket_subprotocols("tgw1_aa_bb").to_vec());
        assert_eq!(t.expires_at_ms, 5);
        assert!(!format!("{t:?}").contains("tgw1_aa_bb"));

        // A missing or unexpected list is rebuilt from the ticket.
        for body in [
            r#"{"ticket":"tgw1_aa_bb","expires_at":5}"#,
            r#"{"ticket":"tgw1_aa_bb","protocols":["evil"],"expires_at":5}"#,
        ] {
            let t = parse_ws_ticket(&ok(body)).unwrap();
            assert_eq!(t.protocols, ticket_subprotocols("tgw1_aa_bb").to_vec());
        }

        for body in [
            r#"{"ticket":""}"#,
            r#"{"ticket":"a b"}"#,
            r#"{"ticket":"x,y"}"#,
            "nope",
        ] {
            assert!(
                matches!(
                    parse_ws_ticket(&ok(body)),
                    Err(ClientError::InvalidResponse(_))
                ),
                "{body}"
            );
        }
        let e = parse_ws_ticket(&HttpResponse {
            status: 403,
            body: br#"{"error":"needs read","code":"no_scope"}"#.to_vec(),
        })
        .unwrap_err();
        assert!(matches!(e, ClientError::Http { status: 403, .. }));
    }

    #[test]
    fn pairing_requests_carry_code_and_label_and_refuse_non_codes() {
        let req = pair_request(&format!(" {} ", code()), "browser").unwrap();
        assert_eq!((req.method, req.path.as_str()), ("POST", "/v1/pair"));
        let body: serde_json::Value = serde_json::from_slice(req.body.as_ref().unwrap()).unwrap();
        assert_eq!(body["code"], code());
        assert_eq!(body["label"], "browser");
        assert!(pair_request(&format!("tgc1_{ID}_{SECRET}"), "x").is_err());
        assert!(pair_request("hello", "x").is_err());
    }

    #[test]
    fn pairing_responses_yield_a_control_token() {
        let p = parse_pair_response(&ok(&format!(
            r#"{{"token":"tgc1_{ID}_{SECRET}","pairing_id":"p1","scopes":"read,write","approved":false}}"#
        )))
        .unwrap();
        assert_eq!(p.token, format!("tgc1_{ID}_{SECRET}"));
        assert_eq!(
            (p.pairing_id.as_str(), p.scopes.as_str(), p.approved),
            ("p1", "read,write", false)
        );
        assert!(!format!("{p:?}").contains(SECRET));
        let p = parse_pair_response(&ok(&format!(r#"{{"token":"tgc1_{ID}_{SECRET}"}}"#))).unwrap();
        assert!(p.approved);
        assert_eq!((p.device_kind, p.device_policy), (None, None));
        let p = parse_pair_response(&ok(&format!(
            r#"{{"token":"tgc1_{ID}_{SECRET}","approved":false,"device_kind":"phone","device_policy":{{"capability_ids":["me"],"worktree_count":2}}}}"#
        )))
        .unwrap();
        assert_eq!(p.device_kind.as_deref(), Some("phone"));
        assert_eq!(
            p.device_policy,
            Some(PairedDevicePolicy {
                capability_ids: vec!["me".into()],
                worktree_count: 2,
            })
        );

        assert!(parse_pair_response(&ok(r#"{"token":"nope"}"#)).is_err());
        assert!(parse_pair_response(&ok("[]")).is_err());
        let e = parse_pair_response(&HttpResponse {
            status: 401,
            body: br#"{"error":"invalid, expired, or already-redeemed pairing code","code":"unauthorized"}"#
                .to_vec(),
        })
        .unwrap_err();
        assert!(
            matches!(e, ClientError::Http { status: 401, code: Some(ref c), .. } if c == "unauthorized")
        );
    }

    #[test]
    fn pairing_links_read_the_fragment() {
        let link = PairingLink::from_fragment(&format!(
            "#pair={}&api=http%3A%2F%2F127.0.0.1%3A8484&theme=dark",
            code()
        ))
        .unwrap();
        assert_eq!(link.code, code());
        assert_eq!(link.api.as_ref().unwrap().origin(), "http://127.0.0.1:8484");
        assert!(!format!("{link:?}").contains(SECRET));

        // Unescaped api, the daemon's own `t=` key, no api at all.
        let link =
            PairingLink::from_fragment(&format!("pair={}&api=http://127.0.0.1:1", code())).unwrap();
        assert_eq!(link.api.unwrap().authority(), "127.0.0.1:1");
        let link = PairingLink::from_fragment(&format!("#t={}", code())).unwrap();
        assert_eq!(link.api, None);

        for bad in [
            String::new(),
            "#".into(),
            "#api=http://h:1".into(),
            format!("#pair=tgc1_{ID}_{SECRET}"),
            format!("#pair={}&api=nope", code()),
            format!("#pair={}%zz", code()),
        ] {
            assert_eq!(PairingLink::from_fragment(&bad), None, "{bad}");
        }
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b+c%2F").as_deref(), Some("a b c/"));
        assert_eq!(percent_decode("%e2%9c%93").as_deref(), Some("✓"));
        assert_eq!(percent_decode("%"), None);
        assert_eq!(percent_decode("%4"), None);
        assert_eq!(percent_decode("%ff"), None);
    }
}
