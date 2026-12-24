//! The browser transport: `fetch` for control requests and a `WebSocket`
//! (binary type `arraybuffer`) for attach and the event feed.
//!
//! A browser cannot set an `Authorization` header on a WebSocket, and a bearer
//! token must never ride in a URL. So every (re)connect first makes an
//! ordinary authenticated `POST /v1/auth/ws-ticket` (where it *can* send the
//! header) and offers the single-use ticket it gets back in the subprotocol
//! list: `["thegn.v1", "thegn.ticket.<ticket>"]`. The daemon echoes only
//! `thegn.v1`. A ticket lives ~30 s and is consumed on first presentation, so
//! one is minted per connect, never cached.
//!
//! Requests go out with `mode: cors`, `credentials: omit` and `cache:
//! no-store`; the daemon must list this page's origin in `[serve]
//! cors_origins` unless it serves the page itself.
//!
//! `wasm32-unknown-unknown` is single-threaded, and JS handles are `!Send`.
//! The crate's [`Transport`] and [`WsConnection`] are `Send` (the native
//! transport needs that), so the JS-holding futures and the socket are wrapped
//! in [`SendWrapper`]: sound here because nothing can move them to another
//! thread. A build with wasm threads (atomics) that moved a stream to a worker
//! would panic on first use instead of racing.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};
use futures::future::{Either, select};
use js_sys::{Array, Function, Promise, Reflect, Uint8Array};
use send_wrapper::SendWrapper;
use thegn_proto::client_timeouts;
use thegn_proto::control_wire::MAX_WIRE_FRAME;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortController, BinaryType, CloseEvent, Event, Headers, MessageEvent, RequestCache,
    RequestCredentials, RequestInit, RequestMode, Response, WebSocket,
};

use crate::client::Endpoint;
use crate::error::ClientError;
use crate::platform::browser::{
    PairedToken, WebOrigin, pair_via, parse_ws_ticket, ws_ticket_request,
};
use crate::platform::{
    BodyBudget, MAX_QUEUED_BYTES, MAX_QUEUED_MESSAGES, QueueBudget, check_bearer_token,
};
use crate::transport::{
    BoxFuture, HttpRequest, HttpResponse, Transport, WsConnection, WsIncoming, WsOutgoing,
};

/// Default bound on opening a WebSocket (ticket mint + handshake).
pub const DEFAULT_CONNECT_TIMEOUT: Duration = client_timeouts::CONNECT;
/// Default bound on one whole HTTP exchange.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = client_timeouts::REQUEST;
/// Default cap on one HTTP response.
pub const DEFAULT_MAX_RESPONSE: usize = 8 * 1024 * 1024;

/// The browser [`Transport`]. Construct it with [`WebTransport::new`] from an
/// [`Endpoint::Web`] (see [`Endpoint::web`]).
#[derive(Debug, Clone)]
pub struct WebTransport {
    origin: WebOrigin,
    token: String,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_response: usize,
}

impl WebTransport {
    /// A transport for `endpoint`. [`Endpoint::Web`] is the browser's own
    /// form; [`Endpoint::Tcp`] is accepted as `http://<addr>`. A unix socket
    /// is unreachable from a browser.
    pub fn new(endpoint: Endpoint) -> Result<Self, ClientError> {
        let (origin, token) = match endpoint {
            Endpoint::Web { origin, token } => (WebOrigin::parse(&origin)?, token),
            Endpoint::Tcp { addr, token } => (WebOrigin::parse(&format!("http://{addr}"))?, token),
            Endpoint::Unix(_) => {
                return Err(ClientError::Unsupported(
                    "unix-socket endpoints in a browser (use an http(s) origin)",
                ));
            }
            Endpoint::Pipe(_) => {
                return Err(ClientError::Unsupported(
                    "Windows named-pipe endpoints in a browser (use an http(s) origin)",
                ));
            }
        };
        check_bearer_token(&token)?;
        Ok(Self {
            origin,
            token,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_response: DEFAULT_MAX_RESPONSE,
        })
    }

    /// The control API origin this transport talks to.
    pub fn origin(&self) -> &WebOrigin {
        &self.origin
    }

    async fn fetch(&self, req: HttpRequest) -> Result<HttpResponse, ClientError> {
        // `new` already checked it; the field is public-adjacent state, so
        // the request that writes the header checks again.
        check_bearer_token(&self.token)?;
        let request_timeout = req.timeout.unwrap_or(self.request_timeout);
        let url = self.origin.http_url(&req.path);
        let headers = Headers::new().map_err(|e| js_error("fetch headers", &e))?;
        let set = |name: &str, value: &str| {
            headers
                .set(name, value)
                .map_err(|e| js_error("fetch header", &e))
        };
        set("Accept", "application/json")?;
        if !self.token.is_empty() {
            set("Authorization", &format!("Bearer {}", self.token))?;
        }
        if let Some(key) = &req.idempotency_key {
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(ClientError::InvalidRequestOption(
                    "idempotency key must contain printable ASCII",
                ));
            }
            set("Idempotency-Key", key)?;
        }
        let init = RequestInit::new();
        init.set_method(req.method);
        init.set_mode(RequestMode::Cors);
        init.set_credentials(RequestCredentials::Omit);
        init.set_cache(RequestCache::NoStore);
        if let Some(body) = &req.body {
            set("Content-Type", "application/json")?;
            init.set_body(&Uint8Array::from(body.as_slice()).into());
        }
        init.set_headers(&headers);
        // No AbortController (very old engines) only means a timed-out fetch
        // keeps running in the background; the timeout still fires.
        let abort = AbortController::new();
        if let Ok(abort) = &abort {
            init.set_signal(Some(&abort.signal()));
        }
        let promise = global_fetch(&url, &init)?;
        let max = self.max_response;
        let exchange = async move {
            let resp: Response = JsFuture::from(promise)
                .await
                .map_err(|e| ClientError::Connect(format!("fetch {url}: {}", describe(&e))))?
                .dyn_into()
                .map_err(|_| {
                    ClientError::InvalidResponse("fetch did not yield a Response".into())
                })?;
            let status = resp.status();
            let body = read_body_capped(&resp, max).await?;
            Ok(HttpResponse { status, body })
        };
        match select(
            exchange.boxed_local(),
            sleep_js(request_timeout).boxed_local(),
        )
        .await
        {
            Either::Left((result, _)) => result,
            Either::Right(((), _)) => {
                if let Ok(abort) = abort {
                    abort.abort();
                }
                Err(ClientError::RequestTimeout {
                    timeout: request_timeout,
                })
            }
        }
    }

    async fn open_ws(&self, path: String) -> Result<Box<dyn WsConnection>, ClientError> {
        // A fresh single-use ticket per connect: a reconnect never reuses one.
        let ticket = parse_ws_ticket(&self.fetch(ws_ticket_request()).await?)?;
        let protocols = Array::new();
        for p in &ticket.protocols {
            protocols.push(&JsValue::from_str(p));
        }
        let url = self.origin.ws_url(&path);
        let ws = WebSocket::new_with_str_sequence(&url, &protocols)
            .map_err(|e| ClientError::Connect(format!("websocket {url}: {}", describe(&e))))?;
        ws.set_binary_type(BinaryType::Arraybuffer);

        // The handlers cannot apply backpressure, so the queue they fill is
        // bounded: an overflow ends the connection instead of growing memory.
        let (tx, rx) = mpsc::unbounded::<WsIncoming>();
        let budget = Rc::new(RefCell::new(QueueBudget::new(
            MAX_QUEUED_MESSAGES,
            MAX_QUEUED_BYTES,
        )));
        let (open_tx, open_rx) = oneshot::channel::<Result<(), String>>();
        let open_tx = Rc::new(RefCell::new(Some(open_tx)));

        let on_open = {
            let open_tx = Rc::clone(&open_tx);
            Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                if let Some(done) = open_tx.borrow_mut().take() {
                    // best-effort: the opener may have timed out and gone.
                    drop(done.send(Ok(())));
                }
            })
        };
        let on_message = {
            let tx = tx.clone();
            let budget = Rc::clone(&budget);
            let ws = ws.clone();
            Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
                let msg = incoming(&e.data());
                let Some(len) = queued_len(&msg) else {
                    deliver(&tx, msg);
                    return;
                };
                let already_full = budget.borrow().overflowed();
                match budget.borrow_mut().admit(len) {
                    Ok(()) => deliver(&tx, msg),
                    // Already reported: the connection is closing.
                    Err(_) if already_full => {}
                    Err(ClientError::Oversized(why)) => {
                        deliver(&tx, WsIncoming::Oversized(why));
                        // best-effort: the handlers are gone once it closes.
                        drop(ws.close());
                    }
                    Err(_) => {}
                }
            })
        };
        let on_close = {
            let open_tx = Rc::clone(&open_tx);
            Closure::<dyn FnMut(CloseEvent)>::new(move |e: CloseEvent| {
                let reason = if e.reason().is_empty() {
                    format!("closed by the daemon ({})", e.code())
                } else {
                    format!("closed by the daemon ({}): {}", e.code(), e.reason())
                };
                if let Some(done) = open_tx.borrow_mut().take() {
                    // best-effort: the opener may have timed out and gone.
                    drop(done.send(Err(reason.clone())));
                }
                deliver(
                    &tx,
                    WsIncoming::Closed {
                        clean: e.was_clean(),
                        reason,
                    },
                );
            })
        };
        // A browser always follows `error` with `close`, which carries the
        // detail it is willing to share; nothing to do here but not throw.
        let on_error = Closure::<dyn FnMut(Event)>::new(|_: Event| {});
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        ws.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        let conn = WsInner {
            ws,
            rx,
            budget,
            ended: false,
            _handlers: (on_open, on_message, on_close, on_error),
        };

        let opened = match select(open_rx, sleep_js(self.connect_timeout).boxed_local()).await {
            Either::Left((Ok(Ok(())), _)) => Ok(()),
            // The browser hides the HTTP status of a refused upgrade (a bad
            // ticket is a 401 server-side); it surfaces as code 1006.
            Either::Left((Ok(Err(reason)), _)) => Err(ClientError::Connect(format!(
                "websocket handshake to {url} failed: {reason}"
            ))),
            Either::Left((Err(_), _)) => Err(ClientError::Connect(format!(
                "websocket handshake to {url} was abandoned"
            ))),
            Either::Right(((), _)) => Err(ClientError::Connect(format!(
                "websocket handshake timed out after {:?}",
                self.connect_timeout
            ))),
        };
        opened?;
        Ok(Box::new(WebWs(SendWrapper::new(conn))))
    }
}

impl Transport for WebTransport {
    fn request(&self, req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, ClientError>> {
        Box::pin(SendWrapper::new(self.fetch(req)))
    }

    fn websocket(&self, path: String) -> BoxFuture<'_, Result<Box<dyn WsConnection>, ClientError>> {
        Box::pin(SendWrapper::new(self.open_ws(path)))
    }

    fn sleep(&self, delay: Duration) -> BoxFuture<'_, ()> {
        Box::pin(SendWrapper::new(sleep_js(delay)))
    }
}

/// One open browser WebSocket. Frames are queued by the JS event handlers, so
/// a dropped `recv` loses nothing (the cancel-safety `WsConnection` requires).
struct WebWs(SendWrapper<WsInner>);

type Handlers = (
    Closure<dyn FnMut(Event)>,
    Closure<dyn FnMut(MessageEvent)>,
    Closure<dyn FnMut(CloseEvent)>,
    Closure<dyn FnMut(Event)>,
);

struct WsInner {
    ws: WebSocket,
    rx: mpsc::UnboundedReceiver<WsIncoming>,
    /// What `rx` holds unread; `recv` releases what it takes.
    budget: Rc<RefCell<QueueBudget>>,
    /// A `Closed` was yielded; every later `recv` repeats it at once instead
    /// of waiting on handlers that will never fire again.
    ended: bool,
    /// Kept alive for as long as the socket can call them.
    _handlers: Handlers,
}

impl Drop for WsInner {
    fn drop(&mut self) {
        // Detach the handlers before their closures are freed, then close.
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onclose(None);
        self.ws.set_onerror(None);
        if matches!(
            self.ws.ready_state(),
            WebSocket::CONNECTING | WebSocket::OPEN
        ) {
            // best-effort: close() only throws for invalid codes, and none is passed.
            drop(self.ws.close());
        }
    }
}

impl WsConnection for WebWs {
    fn recv(&mut self) -> BoxFuture<'_, WsIncoming> {
        let inner: &mut WsInner = &mut self.0;
        Box::pin(SendWrapper::new(async move {
            if inner.ended {
                return WsIncoming::Closed {
                    clean: false,
                    reason: "the connection already closed".into(),
                };
            }
            let msg = inner.rx.next().await.unwrap_or(WsIncoming::Closed {
                clean: false,
                reason: "the connection ended without a close event".into(),
            });
            if matches!(msg, WsIncoming::Closed { .. }) {
                inner.ended = true;
            }
            if let Some(len) = queued_len(&msg) {
                inner.budget.borrow_mut().release(len);
            }
            msg
        }))
    }

    fn send(&mut self, msg: WsOutgoing) -> BoxFuture<'_, Result<(), ClientError>> {
        let inner: &mut WsInner = &mut self.0;
        let result = if inner.ws.ready_state() != WebSocket::OPEN && msg != WsOutgoing::Close {
            Err(ClientError::Transport(
                "send: the websocket is not open".into(),
            ))
        } else {
            match msg {
                WsOutgoing::Binary(bytes) => inner.ws.send_with_u8_array(&bytes),
                WsOutgoing::Text(text) => inner.ws.send_with_str(&text),
                WsOutgoing::Close => inner.ws.close(),
            }
            .map_err(|e| ClientError::Transport(format!("send: {}", describe(&e))))
        };
        Box::pin(async move { result })
    }
}

/// The size an item counts against the receive queue: data messages only
/// (a close or an oversize notice is a single terminal event).
fn queued_len(msg: &WsIncoming) -> Option<usize> {
    match msg {
        WsIncoming::Binary(b) => Some(b.len()),
        WsIncoming::Text(t) => Some(t.len()),
        WsIncoming::Oversized(_) | WsIncoming::Closed { .. } => None,
    }
}

/// Read a response body, enforcing `max` *while reading*: a declared
/// `Content-Length` over the cap is refused before a byte is buffered, and a
/// streamed body is cancelled the moment it passes the cap. (Buffering it all
/// first and measuring after would let a hostile server make the page hold
/// gigabytes.) An engine without a streaming `body` falls back to one buffered
/// read with the cap checked afterwards.
async fn read_body_capped(resp: &Response, max: usize) -> Result<Vec<u8>, ClientError> {
    let mut budget = BodyBudget::new(max);
    let declared = resp.headers().get("content-length").ok().flatten();
    budget.declared(declared.as_deref())?;
    let body = Reflect::get(resp, &JsValue::from_str("body")).unwrap_or(JsValue::NULL);
    let call = |target: &JsValue, name: &str| -> Option<JsValue> {
        let f: Function = Reflect::get(target, &JsValue::from_str(name))
            .ok()?
            .dyn_into()
            .ok()?;
        f.call0(target).ok()
    };
    let reader = (!body.is_null() && !body.is_undefined())
        .then(|| call(&body, "getReader"))
        .flatten();
    let Some(reader) = reader else {
        let buffer = JsFuture::from(
            resp.array_buffer()
                .map_err(|e| js_error("read response", &e))?,
        )
        .await
        .map_err(|e| ClientError::Transport(format!("read response: {}", describe(&e))))?;
        let bytes = Uint8Array::new(&buffer);
        budget.add(bytes.length() as usize)?;
        return Ok(bytes.to_vec());
    };
    let mut out = Vec::new();
    loop {
        let promise: Promise = call(&reader, "read")
            .and_then(|p| p.dyn_into().ok())
            .ok_or(ClientError::Unsupported("reading a response body stream"))?;
        let chunk = JsFuture::from(promise)
            .await
            .map_err(|e| ClientError::Transport(format!("read response: {}", describe(&e))))?;
        if Reflect::get(&chunk, &JsValue::from_str("done"))
            .ok()
            .and_then(|d| d.as_bool())
            .unwrap_or(true)
        {
            return Ok(out);
        }
        let value = Reflect::get(&chunk, &JsValue::from_str("value")).unwrap_or(JsValue::NULL);
        let bytes = Uint8Array::new(&value);
        if let Err(e) = budget.add(bytes.length() as usize) {
            // best-effort: cancelling only frees the connection sooner.
            drop(call(&reader, "cancel"));
            return Err(e);
        }
        out.extend_from_slice(&bytes.to_vec());
    }
}

/// Queue one incoming item for `recv`.
fn deliver(tx: &mpsc::UnboundedSender<WsIncoming>, msg: WsIncoming) {
    // best-effort: a send only fails once the connection (the receiver) is gone.
    drop(tx.unbounded_send(msg));
}

/// Classify a `MessageEvent.data`.
fn incoming(data: &JsValue) -> WsIncoming {
    if let Some(text) = data.as_string() {
        return if text.len() > MAX_WIRE_FRAME {
            WsIncoming::Oversized(format!("{} byte text message", text.len()))
        } else {
            WsIncoming::Text(text)
        };
    }
    if data.is_instance_of::<js_sys::ArrayBuffer>() {
        let bytes = Uint8Array::new(data);
        let len = bytes.length() as usize;
        return if len > MAX_WIRE_FRAME {
            WsIncoming::Oversized(format!(
                "{len} byte message exceeds the {MAX_WIRE_FRAME} byte frame limit"
            ))
        } else {
            WsIncoming::Binary(bytes.to_vec())
        };
    }
    WsIncoming::Closed {
        clean: false,
        reason: "unexpected websocket message type (binaryType is not arraybuffer?)".into(),
    }
}

/// `globalThis.fetch(url, init)` — works on a page and in a worker.
fn global_fetch(url: &str, init: &RequestInit) -> Result<Promise, ClientError> {
    let global = js_sys::global();
    let fetch: Function = Reflect::get(&global, &JsValue::from_str("fetch"))
        .ok()
        .and_then(|f| f.dyn_into().ok())
        .ok_or(ClientError::Unsupported(
            "fetch in this JavaScript environment",
        ))?;
    fetch
        .call2(&global, &JsValue::from_str(url), init)
        .map_err(|e| ClientError::Connect(format!("fetch {url}: {}", describe(&e))))?
        .dyn_into()
        .map_err(|_| ClientError::InvalidResponse("fetch did not return a Promise".into()))
}

/// `setTimeout` as a future (resolves at once if there is no timer API).
fn sleep_js(delay: Duration) -> impl std::future::Future<Output = ()> {
    let ms = i32::try_from(delay.as_millis()).unwrap_or(i32::MAX);
    let promise = Promise::new(&mut |resolve: Function, _reject: Function| {
        let global = js_sys::global();
        let set_timeout: Option<Function> = Reflect::get(&global, &JsValue::from_str("setTimeout"))
            .ok()
            .and_then(|f| f.dyn_into().ok());
        let armed = set_timeout
            .map(|f| f.call2(&global, &resolve, &JsValue::from(ms)).is_ok())
            .unwrap_or(false);
        if !armed {
            // best-effort: resolving a fresh promise cannot meaningfully fail.
            drop(resolve.call0(&JsValue::UNDEFINED));
        }
    });
    let wait = JsFuture::from(promise);
    async move {
        // best-effort: a rejected timer promise just ends the sleep early.
        drop(wait.await);
    }
}

fn describe(e: &JsValue) -> String {
    e.as_string()
        .or_else(|| {
            e.dyn_ref::<js_sys::Error>()
                .map(|err| String::from(err.message()))
        })
        .unwrap_or_else(|| format!("{e:?}"))
}

fn js_error(what: &str, e: &JsValue) -> ClientError {
    ClientError::Transport(format!("{what}: {}", describe(e)))
}

/// The browser default: [`WebTransport`] for `endpoint`.
pub fn default_transport(endpoint: Endpoint) -> Result<Arc<dyn Transport>, ClientError> {
    Ok(Arc::new(WebTransport::new(endpoint)?))
}

/// [`default_transport`] with the caller's options. A page cannot be talked
/// into plaintext by an option: the browser's own origin policy
/// ([`super::policy`]) decides what a page may reach, so the options do not
/// apply here.
pub fn default_transport_with(
    endpoint: Endpoint,
    _options: crate::TransportOptions,
) -> Result<Arc<dyn Transport>, ClientError> {
    default_transport(endpoint)
}

/// Redeem a single-use pairing `code` against the control API at `origin`
/// (`http(s)://host:port`) and return the control token. Unauthenticated: the
/// code is the credential. `label` names this device in `thegn pair list`.
pub async fn pair(origin: &str, code: &str, label: &str) -> Result<PairedToken, ClientError> {
    let transport = WebTransport::new(Endpoint::web(origin, "")?)?;
    pair_via(&transport, code, label).await
}

/// A uniform sample in `[0, 1)` for reconnect jitter (`Math.random`).
pub fn jitter_unit() -> f64 {
    js_sys::Math::random()
}

/// Milliseconds for the reconnect health window. `Date.now`: wall-clock, so a
/// clock step can shorten or lengthen one window, never corrupt state
/// (differences saturate).
pub fn monotonic_ms() -> u64 {
    js_sys::Date::now() as u64
}

/// Milliseconds for input freshness. The wall clock counts time spent asleep.
/// `Date.now()` matches `monotonic_ms()` here, including its wall-clock step behavior.
pub fn input_clock_ms() -> u64 {
    js_sys::Date::now() as u64
}

/// Attach client ids are `thegn-web-<ms>-<random>`: distinct per page load,
/// so a reload never collides with the previous page's subscription.
pub fn client_id_prefix() -> String {
    let now = js_sys::Date::now() as u64;
    let nonce = (js_sys::Math::random() * f64::from(u32::MAX)) as u32;
    format!("thegn-web-{now:x}-{nonce:08x}")
}
