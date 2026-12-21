//! THE-3156 throwaway spike: the thegn control API over iroh from a
//! phone-shaped client.
//!
//! One long-lived endpoint, one connection, one bi-stream carrying HTTP/1.1
//! with keep-alive, the way the daemon's iroh listener expects. Bodies are
//! untyped JSON.
//!
//! The library touches no filesystem: the iroh secret key and the bearer token
//! live in memory and are handed back to the caller
//! ([`Client::secret_key_bytes`], [`Client::token`]) to store however the host
//! app likes.
//!
//! The invitation schema accepted by [`parse_invitation`] follows the M-REL-5
//! wire contract; see `mobile/spike/README.md`.

use std::fmt;
use std::net::SocketAddr;
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Body, Bytes};
use hyper::client::conn::http1::SendRequest;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use url::Url;

/// ALPN the daemon's control listener accepts.
pub const ALPN: &[u8] = b"thegn/control/v1";
/// Largest response body accepted (mirrors the desktop client's default).
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Largest invitation text accepted, matching the desktop invitation contract.
pub const MAX_INVITE_BYTES: usize = 4 * 1024;
/// Prefix of the QR / text form of an invitation.
pub const INVITE_PREFIX: &str = "thegn-invite:";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Invitation
// ---------------------------------------------------------------------------

/// A parsed, validated invitation.
#[derive(Clone, PartialEq, Eq)]
pub struct Invitation {
    pub endpoint_id: String,
    pub addresses: Vec<SocketAddr>,
    pub relay_urls: Vec<String>,
    pub code: String,
    pub label: String,
}

impl fmt::Debug for Invitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Invitation")
            .field("endpoint_id", &self.endpoint_id)
            .field("addresses", &self.addresses)
            .field("relay_urls", &self.relay_urls)
            .field("code", &"[REDACTED]")
            .field("label", &self.label)
            .finish()
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireInvitation {
    #[serde(default = "default_invitation_version")]
    v: u64,
    endpoint_id: String,
    #[serde(default)]
    addresses: Vec<String>,
    #[serde(default)]
    relay_urls: Vec<String>,
    code: String,
    #[serde(default)]
    label: String,
}

fn default_invitation_version() -> u64 {
    1
}

/// Parse invitation text: JSON, or `thegn-invite:` followed by base64url JSON.
///
/// M-REL-5 schema: `{v?, endpoint_id, addresses?, relay_urls?, code, label?}`.
/// An omitted version means v1, which cannot contain relay URLs.
pub fn parse_invitation(text: &str) -> Result<Invitation> {
    ensure!(
        text.len() <= MAX_INVITE_BYTES,
        "invitation exceeds {MAX_INVITE_BYTES} bytes"
    );
    let input = text.trim_ascii();
    let json: &[u8] = if let Some(rest) = input.strip_prefix(INVITE_PREFIX) {
        let padded = GeneralPurpose::new(
            &base64::alphabet::URL_SAFE,
            GeneralPurposeConfig::new()
                .with_decode_padding_mode(DecodePaddingMode::Indifferent),
        );
        let bytes = URL_SAFE_NO_PAD
            .decode(rest)
            .or_else(|_| padded.decode(rest))
            .context("invitation text form is not base64url")?;
        ensure!(
            bytes.len() <= MAX_INVITE_BYTES,
            "invitation exceeds {MAX_INVITE_BYTES} bytes"
        );
        bytes.as_slice()
    } else {
        input.as_bytes()
    };
    let wire: WireInvitation = serde_json::from_slice(json).context("invalid invitation JSON")?;
    let version = wire.v;
    ensure!(
        matches!(version, 1 | 2),
        "unsupported invitation version {version}"
    );
    let endpoint_id = wire.endpoint_id;
    iroh::EndpointId::from_str(&endpoint_id).context("invalid invitation endpoint ID")?;
    let code = wire.code;
    ensure!(!code.is_empty(), "invitation has no pairing code");
    let label = wire.label;

    let mut addresses = Vec::new();
    for address in wire.addresses {
        let socket = SocketAddr::from_str(&address)
            .with_context(|| format!("invalid direct socket address {address:?}"))?;
        ensure!(
            !socket.ip().is_unspecified() && socket.port() != 0,
            "invitation address must have a concrete IP and port"
        );
        addresses.push(socket);
    }
    let mut relay_urls = Vec::new();
    ensure!(
        version != 1 || wire.relay_urls.is_empty(),
        "version 1 invitations cannot carry relay URLs"
    );
    for (index, raw) in wire.relay_urls.into_iter().enumerate() {
        ensure!(is_valid_relay_url(&raw), "invalid relay URL at index {index}");
        let url = iroh::RelayUrl::from_str(&raw)
            .with_context(|| format!("invalid relay URL at index {index}"))?;
        relay_urls.push(url.to_string());
    }
    ensure!(
        !addresses.is_empty() || !relay_urls.is_empty(),
        "invitation has neither a direct address nor a relay URL"
    );
    Ok(Invitation {
        endpoint_id,
        addresses,
        relay_urls,
        code,
        label,
    })
}

fn is_valid_relay_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

/// Relay mode for the client endpoint: a custom map of exactly the
/// invitation's relays, or disabled when it has none.
pub fn relay_mode_for(inv: &Invitation) -> Result<iroh::endpoint::RelayMode> {
    use iroh::endpoint::RelayMode;
    if inv.relay_urls.is_empty() {
        return Ok(RelayMode::Disabled);
    }
    let urls = inv
        .relay_urls
        .iter()
        .map(|u| iroh::RelayUrl::from_str(u).map_err(anyhow::Error::from))
        .collect::<Result<Vec<_>>>()?;
    Ok(RelayMode::Custom(
        urls.into_iter().collect::<iroh::RelayMap>(),
    ))
}

/// Dial target: the invitation's IP addresses plus its relay URLs.
pub fn endpoint_addr_for(inv: &Invitation) -> Result<iroh::EndpointAddr> {
    let id = iroh::EndpointId::from_str(&inv.endpoint_id)?;
    let mut addrs: Vec<iroh::TransportAddr> = inv
        .addresses
        .iter()
        .map(|a| iroh::TransportAddr::Ip(*a))
        .collect();
    for url in &inv.relay_urls {
        addrs.push(iroh::TransportAddr::Relay(iroh::RelayUrl::from_str(url)?));
    }
    Ok(iroh::EndpointAddr::from_parts(id, addrs))
}

// ---------------------------------------------------------------------------
// ANSI
// ---------------------------------------------------------------------------

/// Strip terminal escape sequences and return plain text.
///
/// CSI, OSC, DCS/SOS/PM/APC strings and two-byte escapes are dropped. A
/// cursor-position move (`CUP`/`HVP`) to a different row emits a newline.
/// `\r\n` becomes `\n`, a lone `\r` and other C0 controls (except `\t`) are
/// dropped, and trailing spaces are trimmed from every line.
pub fn strip_ansi(bytes: &[u8]) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut row: u32 = 1;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            0x1b => {
                let Some(&next) = bytes.get(i + 1) else { break };
                match next {
                    b'[' => {
                        let start = i + 2;
                        let mut j = start;
                        while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                            j += 1;
                        }
                        if j < bytes.len() && matches!(bytes[j], b'H' | b'f') {
                            let params = std::str::from_utf8(&bytes[start..j]).unwrap_or("");
                            let target = params
                                .split(';')
                                .next()
                                .and_then(|p| p.parse::<u32>().ok())
                                .unwrap_or(1)
                                .max(1);
                            if target != row {
                                out.push(b'\n');
                                row = target;
                            }
                        }
                        i = j + 1;
                    }
                    b']' | b'P' | b'X' | b'^' | b'_' => {
                        // String sequences end at BEL (OSC) or ST (ESC \).
                        let mut j = i + 2;
                        while j < bytes.len() {
                            if bytes[j] == 0x07 && next == b']' {
                                j += 1;
                                break;
                            }
                            if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                                j += 2;
                                break;
                            }
                            j += 1;
                        }
                        i = j;
                    }
                    _ => i += 2,
                }
            }
            b'\r' => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    out.push(b'\n');
                    row = row.saturating_add(1);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'\n' => {
                out.push(b'\n');
                row = row.saturating_add(1);
                i += 1;
            }
            b'\t' => {
                out.push(b'\t');
                i += 1;
            }
            0x00..=0x1f | 0x7f => i += 1,
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out)
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

/// Build one control request. Pure, so tests can check the wire shape.
pub fn build_request(
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> Result<hyper::Request<Full<Bytes>>> {
    let mut builder = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header(hyper::header::HOST, "thegn-daemon");
    if let Some(token) = token {
        builder = builder.header(hyper::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let bytes = match body {
        Some(value) => {
            let bytes = serde_json::to_vec(value)?;
            builder = builder
                .header(hyper::header::CONTENT_TYPE, "application/json")
                .header(hyper::header::CONTENT_LENGTH, bytes.len());
            Bytes::from(bytes)
        }
        None => Bytes::new(),
    };
    builder
        .body(Full::new(bytes))
        .context("build control request")
}

/// Collect a body, rejecting a declared or streamed size over `max`.
pub async fn collect_capped<B>(mut body: B, max: usize) -> Result<Bytes>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    if body.size_hint().lower() > max as u64 {
        bail!("response exceeds size bound");
    }
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.context("control response body")?;
        if let Ok(data) = frame.into_data() {
            if out.len().saturating_add(data.len()) > max {
                bail!("response exceeds size bound");
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(Bytes::from(out))
}

/// Read a response: refuse a `Content-Length` over `max` before reading, then
/// collect the body under the same cap.
pub async fn read_response<B>(response: hyper::Response<B>, max: usize) -> Result<(u16, Bytes)>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let status = response.status().as_u16();
    if let Some(len) = response.headers().get(hyper::header::CONTENT_LENGTH) {
        let len: u64 = len
            .to_str()
            .ok()
            .and_then(|v| v.parse().ok())
            .context("invalid Content-Length")?;
        ensure!(len <= max as u64, "response exceeds size bound");
    }
    let body = collect_capped(response.into_body(), max).await?;
    Ok((status, body))
}

fn session_segment(session: &str) -> Result<&str> {
    ensure!(
        !session.is_empty()
            && session != "."
            && session != ".."
            && session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')),
        "session id must match [A-Za-z0-9._-]+"
    );
    Ok(session)
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// One QUIC bi-stream as a Tokio byte stream.
struct QuicIo {
    send: iroh::endpoint::SendStream,
    recv: iroh::endpoint::RecvStream,
}

impl AsyncRead for QuicIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.recv).poll_read(cx, buf)
    }
}

impl AsyncWrite for QuicIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

struct Live {
    connection: iroh::endpoint::Connection,
    sender: SendRequest<Full<Bytes>>,
    task: tokio::task::JoinHandle<()>,
}

impl Live {
    fn is_gone(&self) -> bool {
        self.sender.is_closed() || self.connection.close_reason().is_some()
    }

    fn shutdown(self) {
        self.task.abort();
        self.connection.close(0u32.into(), b"bye");
    }
}

/// Which network path the live connection uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Path {
    Direct { addr: SocketAddr },
    Relay { url: String },
    None,
}

/// Result of `POST /v1/pair`.
#[derive(Clone, PartialEq, Eq)]
pub struct Paired {
    pub token: String,
    pub pairing_id: String,
    pub approved: bool,
}

impl fmt::Debug for Paired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Paired")
            .field("token", &"[REDACTED]")
            .field("pairing_id", &self.pairing_id)
            .field("approved", &self.approved)
            .finish()
    }
}

/// The spike client: one endpoint, at most one live connection.
pub struct Client {
    endpoint: iroh::Endpoint,
    addr: iroh::EndpointAddr,
    invitation: Invitation,
    token: Option<String>,
    conn: Option<Live>,
    ever_connected: bool,
    last_reconnect: Option<Duration>,
}

impl Client {
    /// Parse the invitation and bind the endpoint. Does not dial yet.
    ///
    /// `secret_key` restores a stored iroh identity; without one a fresh key is
    /// generated and can be read back with [`Client::secret_key_bytes`].
    pub async fn new(
        invitation_text: &str,
        secret_key: Option<[u8; 32]>,
        token: Option<String>,
    ) -> Result<Self> {
        Self::new_with_ip_transports(invitation_text, secret_key, token, true).await
    }

    /// Parse the invitation and bind with IP transports disabled for relay-only checks.
    pub async fn new_relay_only(
        invitation_text: &str,
        secret_key: Option<[u8; 32]>,
        token: Option<String>,
    ) -> Result<Self> {
        Self::new_with_ip_transports(invitation_text, secret_key, token, false).await
    }

    async fn new_with_ip_transports(
        invitation_text: &str,
        secret_key: Option<[u8; 32]>,
        token: Option<String>,
        ip_transports: bool,
    ) -> Result<Self> {
        use iroh::endpoint::presets::Minimal;

        let invitation = parse_invitation(invitation_text)?;
        let addr = endpoint_addr_for(&invitation)?;
        // Minimal preset: no n0 DNS lookup. Address lookup is cleared too.
        let mut builder = iroh::Endpoint::builder(Minimal)
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(relay_mode_for(&invitation)?)
            .clear_address_lookup();
        if !ip_transports {
            builder = builder.clear_ip_transports();
        }
        if let Some(bytes) = secret_key {
            builder = builder.secret_key(iroh::SecretKey::from_bytes(&bytes));
        }
        let endpoint = builder.bind().await.context("bind iroh endpoint")?;
        Ok(Self {
            endpoint,
            addr,
            invitation,
            token,
            conn: None,
            ever_connected: false,
            last_reconnect: None,
        })
    }

    /// The invitation this client was built from.
    pub fn invitation(&self) -> &Invitation {
        &self.invitation
    }

    /// The iroh secret key, for the caller to store.
    pub fn secret_key_bytes(&self) -> [u8; 32] {
        self.endpoint.secret_key().to_bytes()
    }

    /// The bearer token, for the caller to store.
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// How long the most recent reconnect took, if one has happened.
    pub fn last_reconnect(&self) -> Option<Duration> {
        self.last_reconnect
    }

    async fn dial(&self) -> Result<Live> {
        let fut = async {
            let connection = self
                .endpoint
                .connect(self.addr.clone(), ALPN)
                .await
                .context("connect to daemon")?;
            // The daemon accepts exactly one bi-stream per connection.
            let (send, recv) = connection.open_bi().await.context("open control stream")?;
            let io = hyper_util::rt::TokioIo::new(QuicIo { send, recv });
            let (sender, conn) = hyper::client::conn::http1::handshake(io)
                .await
                .context("HTTP/1.1 handshake")?;
            let task = tokio::spawn(async move {
                let _ = conn.await;
            });
            Ok::<_, anyhow::Error>(Live {
                connection,
                sender,
                task,
            })
        };
        tokio::time::timeout(CONNECT_TIMEOUT, fut)
            .await
            .map_err(|_| anyhow!("connect timed out"))?
    }

    /// Drop any dead connection and dial once. The time is recorded only for
    /// a re-connect, not for the first dial.
    async fn reconnect(&mut self) -> Result<()> {
        if let Some(live) = self.conn.take() {
            live.shutdown();
        }
        let started = Instant::now();
        let live = self.dial().await?;
        if self.ever_connected {
            self.last_reconnect = Some(started.elapsed());
        }
        self.ever_connected = true;
        self.conn = Some(live);
        Ok(())
    }

    /// Make sure a live sender is ready. Reconnects at most once.
    async fn ready(&mut self, reconnected: &mut bool) -> Result<()> {
        if self.conn.as_ref().is_none_or(Live::is_gone) {
            if *reconnected {
                bail!("connection lost again after reconnect");
            }
            *reconnected = true;
            self.reconnect().await?;
        }
        let ok = match self.conn.as_mut() {
            Some(live) => live.sender.ready().await.is_ok(),
            None => false,
        };
        if !ok {
            ensure!(!*reconnected, "connection not ready after reconnect");
            *reconnected = true;
            self.reconnect().await?;
            let live = self.conn.as_mut().context("no connection")?;
            live.sender.ready().await.context("connection not ready")?;
        }
        Ok(())
    }

    /// One request/response on the shared stream.
    ///
    /// Reconnects at most once. A request that failed after it may have been
    /// sent is retried only when it is a `GET`; a `POST` is never re-sent, so
    /// input cannot be doubled.
    async fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        bearer: bool,
    ) -> Result<Value> {
        let mut reconnected = false;
        loop {
            self.ready(&mut reconnected).await?;
            let token = if bearer { self.token.as_deref() } else { None };
            let request = build_request(method, path, token, body)?;
            let live = self.conn.as_mut().context("no connection")?;
            let sent = tokio::time::timeout(REQUEST_TIMEOUT, async {
                let response = live.sender.send_request(request).await?;
                read_response(response, MAX_RESPONSE_BYTES).await
            })
            .await
            .map_err(|_| anyhow!("request timed out"))
            .and_then(|r| r);
            let (status, bytes) = match sent {
                Ok(ok) => ok,
                Err(error) => {
                    // The stream state is unknown now; never reuse it.
                    if let Some(live) = self.conn.take() {
                        live.shutdown();
                    }
                    // A GET is safe to repeat; `ready` reconnects (once) next pass.
                    if method == "GET" && !reconnected {
                        continue;
                    }
                    return Err(error.context(format!("{method} {path}")));
                }
            };
            let value = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("{method} {path}: response is not JSON"))?
            };
            if !(200..300).contains(&status) {
                bail!("HTTP {status}: {value}");
            }
            return Ok(value);
        }
    }

    /// `POST /v1/pair` with the invitation's code. Stores the returned token.
    pub async fn pair(&mut self, label: &str) -> Result<Paired> {
        let body = json!({ "code": self.invitation.code, "label": label });
        let v = self.request("POST", "/v1/pair", Some(&body), false).await?;
        let token = v["token"]
            .as_str()
            .context("pair reply has no token")?
            .to_owned();
        let paired = Paired {
            pairing_id: v["pairing_id"].as_str().unwrap_or_default().to_owned(),
            approved: v["approved"].as_bool().unwrap_or(false),
            token: token.clone(),
        };
        self.token = Some(token);
        Ok(paired)
    }

    /// `GET /v1/me`.
    pub async fn me(&mut self) -> Result<Value> {
        self.request("GET", "/v1/me", None, true).await
    }

    /// `GET /v1/sessions`: the `sessions` array.
    pub async fn list_sessions(&mut self) -> Result<Vec<Value>> {
        let v = self.request("GET", "/v1/sessions", None, true).await?;
        match v.get("sessions") {
            Some(Value::Array(items)) => Ok(items.clone()),
            _ => bail!("session roster is missing sessions"),
        }
    }

    /// `GET /v1/sessions/{s}/snapshot`, decoded and stripped to plain text.
    pub async fn snapshot_text(&mut self, session: &str) -> Result<String> {
        let path = format!("/v1/sessions/{}/snapshot", session_segment(session)?);
        let v = self.request("GET", &path, None, true).await?;
        let b64 = v["ansi_b64"].as_str().context("snapshot has no ansi_b64")?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .context("snapshot ansi_b64 is not base64")?;
        Ok(strip_ansi(&bytes))
    }

    /// `POST /v1/sessions/{s}/input` `{text, enter}`.
    pub async fn send_input(&mut self, session: &str, text: &str, enter: bool) -> Result<()> {
        let path = format!("/v1/sessions/{}/input", session_segment(session)?);
        let body = json!({ "text": text, "enter": enter });
        self.request("POST", &path, Some(&body), true).await?;
        Ok(())
    }

    /// The path the live connection currently uses: the selected one, or the
    /// first open one when none is selected.
    pub fn path(&self) -> Path {
        let Some(live) = self.conn.as_ref().filter(|l| !l.is_gone()) else {
            return Path::None;
        };
        let paths = live.connection.paths();
        let chosen = paths
            .iter()
            .find(|p| p.is_selected())
            .or_else(|| paths.iter().next());
        match chosen.map(|p| p.remote_addr().clone()) {
            Some(iroh::TransportAddr::Ip(addr)) => Path::Direct { addr },
            Some(iroh::TransportAddr::Relay(url)) => Path::Relay {
                url: url.to_string(),
            },
            _ => Path::None,
        }
    }

    /// Tell iroh the network changed (Wi-Fi to cellular, for example).
    pub async fn network_change(&self) {
        self.endpoint.network_change().await;
    }

    /// Close the connection and the endpoint.
    pub async fn close(mut self) {
        if let Some(live) = self.conn.take() {
            live.shutdown();
        }
        self.endpoint.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint_id() -> String {
        iroh::SecretKey::from_bytes(&[3; 32]).public().to_string()
    }

    fn v2_json() -> String {
        json!({
            "v": 2,
            "endpoint_id": endpoint_id(),
            "addresses": [],
            "relay_urls": ["https://relay.example/"],
            "code": "c",
            "label": "l",
        })
        .to_string()
    }

    fn v1_json() -> String {
        json!({
            "endpoint_id": endpoint_id(),
            "addresses": ["192.0.2.1:4433"],
            "code": "c",
        })
        .to_string()
    }

    #[test]
    fn parses_v2_invitation_with_relay() {
        let inv = parse_invitation(&v2_json()).unwrap();
        assert_eq!(inv.endpoint_id, endpoint_id());
        assert!(inv.addresses.is_empty());
        assert_eq!(inv.relay_urls, vec!["https://relay.example/".to_owned()]);
        assert_eq!(inv.code, "c");
        assert_eq!(inv.label, "l");
        match relay_mode_for(&inv).unwrap() {
            iroh::endpoint::RelayMode::Custom(map) => assert_eq!(map.len(), 1),
            other => panic!("expected custom relay mode, got {other:?}"),
        }
        let addr = endpoint_addr_for(&inv).unwrap();
        assert_eq!(addr.relay_urls().count(), 1);

        let direct = json!({
            "endpoint_id": endpoint_id(),
            "addresses": ["192.0.2.1:4433"],
            "code": "c",
        })
        .to_string();
        let inv = parse_invitation(&direct).unwrap();
        assert_eq!(inv.addresses, vec!["192.0.2.1:4433".parse().unwrap()]);
        assert!(matches!(
            relay_mode_for(&inv).unwrap(),
            iroh::endpoint::RelayMode::Disabled
        ));

        let neither = json!({ "endpoint_id": endpoint_id(), "code": "c" }).to_string();
        assert!(parse_invitation(&neither).is_err());
        let unspecified = json!({
            "endpoint_id": endpoint_id(), "addresses": ["0.0.0.0:1"], "code": "c",
        })
        .to_string();
        assert!(parse_invitation(&unspecified).is_err());
    }

    #[test]
    fn parses_v1_without_version_and_rejects_v1_relay() {
        let inv = parse_invitation(&v1_json()).unwrap();
        assert!(inv.relay_urls.is_empty());
        assert_eq!(inv.addresses, vec!["192.0.2.1:4433".parse().unwrap()]);
        let with_relay = json!({
            "endpoint_id": endpoint_id(), "relay_urls": ["https://relay.example/"], "code": "c",
        }).to_string();
        assert!(parse_invitation(&with_relay).is_err());
        let explicit_v1 = with_relay.replace("{", "{\"v\":1,");
        assert!(parse_invitation(&explicit_v1).is_err());
    }

    #[test]
    fn invitation_size_limit_is_checked_before_trimming() {
        let json = v1_json();
        let at_limit = format!("{json}{}", " ".repeat(MAX_INVITE_BYTES - json.len()));
        assert_eq!(at_limit.len(), MAX_INVITE_BYTES);
        assert!(parse_invitation(&at_limit).is_ok());
        assert!(parse_invitation(&format!("{at_limit} ")).is_err());
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        let qr = format!("{INVITE_PREFIX}{encoded}");
        let at_qr_limit = format!("{qr}{}", " ".repeat(MAX_INVITE_BYTES - qr.len()));
        assert!(parse_invitation(&at_qr_limit).is_ok());
        assert!(parse_invitation(&format!("{at_qr_limit} ")).is_err());
    }

    #[test]
    fn rejects_unknown_duplicate_and_invalid_invitation_fields() {
        let base = v1_json();
        assert!(parse_invitation(&base.replace("{", "{\"unknown\":true,")).is_err());
        assert!(parse_invitation(&base.replace("{", "{\"code\":\"other\",")).is_err());
        for invalid in [
            base.replace("{", "{\"v\":null,"),
            base.replace("{", "{\"v\":3,"),
            base.replace("\"code\":\"c\"", "\"code\":null"),
            base.replace("\"addresses\":[", "\"addresses\":null,\"unused\":["),
            base.replace("\"addresses\":[", "\"addresses\":[null,"),
            base.replace("\"endpoint_id\":", "\"endpoint_id\":null,\"unused\":"),
        ] {
            assert!(parse_invitation(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn parses_qr_text_form() {
        let json = v2_json();
        let from_json = parse_invitation(&json).unwrap();
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes());
        let text = format!("  \n{INVITE_PREFIX}{encoded}\n ");
        assert_eq!(parse_invitation(&text).unwrap(), from_json);
        let padded = base64::engine::general_purpose::URL_SAFE.encode(json.as_bytes());
        assert_eq!(
            parse_invitation(&format!("{INVITE_PREFIX}{padded}")).unwrap(),
            from_json
        );
        assert!(parse_invitation("thegn-invite:!!!not base64!!!").is_err());
        let not_json = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"hello");
        assert!(parse_invitation(&format!("{INVITE_PREFIX}{not_json}")).is_err());
    }

    #[test]
    fn rejects_invitation_with_credentialed_relay() {
        for url in [
            "http://relay.example/",
            "https://relay.example/#fragment",
            "https://user:secret@relay.example",
            "https://relay.example/?token=x",
        ] {
            let text = json!({
                "endpoint_id": endpoint_id(), "relay_urls": [url], "code": "c",
            })
            .to_string();
            let err = parse_invitation(&text).unwrap_err().to_string();
            assert!(err.contains("index 0"), "{err}");
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[test]
    fn invitation_and_pair_debug_redact_secrets() {
        let invite = v2_json().replace("\"code\":\"c\"", "\"code\":\"pair-secret\"");
        let debug = format!("{:?}", parse_invitation(&invite).unwrap());
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("pair-secret"));
        let paired = Paired {
            token: "bearer-secret".into(),
            pairing_id: "pairing".into(),
            approved: true,
        };
        let debug = format!("{paired:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("bearer-secret"));
    }

    #[test]
    fn strips_ansi_to_text() {
        let input = b"\x1b[1;31mred\x1b[0m\r\n\x1b]0;title\x07next\x1b[3;1Hrow3";
        assert_eq!(strip_ansi(input), "red\nnext\nrow3");
        assert_eq!(strip_ansi(b"a\x1bP1$r\x1b\\b\rc\x07  \n"), "abc\n");
    }

    #[tokio::test]
    async fn http_request_is_wellformed_with_bearer() {
        let body = json!({ "text": "echo hi", "enter": true });
        let req = build_request("POST", "/v1/sessions/s1/input", Some("tok"), Some(&body)).unwrap();
        assert_eq!(req.method(), hyper::Method::POST);
        assert_eq!(req.uri(), "/v1/sessions/s1/input");
        let h = req.headers();
        assert_eq!(h["authorization"], "Bearer tok");
        assert_eq!(h["host"], "thegn-daemon");
        assert_eq!(h["content-type"], "application/json");
        let expected = serde_json::to_vec(&body).unwrap();
        assert_eq!(h["content-length"], expected.len().to_string().as_str());
        let bytes = req.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), expected.as_slice());

        let req = build_request("GET", "/v1/me", None, None).unwrap();
        assert!(req.headers().get("authorization").is_none());
        assert!(req.headers().get("content-type").is_none());
    }

    /// A body that streams its chunks without announcing a size.
    struct Chunks(Vec<Bytes>);

    impl Body for Chunks {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
            if self.0.is_empty() {
                Poll::Ready(None)
            } else {
                Poll::Ready(Some(Ok(hyper::body::Frame::data(self.0.remove(0)))))
            }
        }
    }

    #[tokio::test]
    async fn rejects_response_over_size_bound() {
        let err = collect_capped(Full::new(Bytes::from(vec![0u8; 11])), 10)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("size bound"));
        let ok = collect_capped(Full::new(Bytes::from(vec![0u8; 10])), 10)
            .await
            .unwrap();
        assert_eq!(ok.len(), 10);

        let streamed = Chunks(vec![Bytes::from(vec![0u8; 6]), Bytes::from(vec![0u8; 6])]);
        assert!(collect_capped(streamed, 10).await.is_err());

        // Declared length over the bound is refused before the body is read.
        let response = hyper::Response::builder()
            .header("content-length", "100")
            .body(Chunks(vec![Bytes::from_static(b"{}")]))
            .unwrap();
        let err = read_response(response, 10).await.unwrap_err();
        assert!(err.to_string().contains("size bound"));
        let response = hyper::Response::builder()
            .status(200)
            .body(Chunks(vec![Bytes::from_static(b"{}")]))
            .unwrap();
        let (status, body) = read_response(response, 10).await.unwrap();
        assert_eq!((status, body.as_ref()), (200, b"{}".as_ref()));
    }

    #[test]
    fn session_ids_are_restricted() {
        assert!(session_segment("s1.a_b-c").is_ok());
        for bad in ["", ".", "..", "a/b", "a b", "a%2f"] {
            assert!(session_segment(bad).is_err(), "{bad:?}");
        }
    }
}
