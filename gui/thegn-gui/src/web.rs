//! The browser entry point. `web/build.sh` builds this crate as a cdylib for
//! `wasm32-unknown-unknown` and runs `wasm-bindgen --target web`;
//! `web/index.html` imports the generated module, which calls [`start`].
//!
//! Connection, in order:
//! 1. `#demo` in the URL → the built-in demo (fake data, no daemon).
//! 2. `#pair=<code>&api=<origin>` → if the origin is not one the user already
//!    chose (`decide_pairing`), ask first (a modal naming the full origin;
//!    cancel is the default). Then redeem the code (`POST /v1/pair`), keep the
//!    token in `sessionStorage["thegn.token:<origin>"]` (or `localStorage`
//!    with the explicit `#remember=local` opt-in), strip the spent code from the URL
//!    (`history.replaceState`), connect.
//! 3. A stored token for the last-used origin (`?api=<origin>` overrides) →
//!    connect.
//! 4. Otherwise → the demo, with a banner saying how to connect.
//!
//! A *definite* refusal (revoked/unknown token) discards the stored token
//! (see `forget_token`); a token still waiting for operator approval is kept
//! and retried (see `mark_pending`).
//! Startup failures go to `console.error` AND the page's `#status` element.

use wasm_bindgen::prelude::*;

use crate::detach::DETACHED_KEY;
use crate::shell::{Options, run};
use thegn_client::platform::{PairDecision, PairPrompt, PairingLink, WebOrigin, decide_pairing};
use thegn_gfx::LatencyMode;

/// How the web shell reaches a daemon.
#[derive(Clone, Debug, Default)]
pub struct WebLive {
    /// Control API origin (`http(s)://host:port`).
    pub origin: String,
    /// A stored control token.
    pub token: Option<String>,
    /// A pairing code to redeem first.
    pub pair_code: Option<String>,
    /// Set when the link names an origin the user has not chosen: the code
    /// must not be sent until they confirm.
    pub confirm: Option<PairPrompt>,
    /// The stored token was redeemed under `require_approval` and has not yet
    /// been seen working: a 401 means "wait", not "revoked".
    pub pending: bool,
}

struct ConsoleLog;

impl log::Log for ConsoleLog {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            let line = format!("[{}] {}: {}", r.level(), r.target(), r.args());
            match r.level() {
                log::Level::Error => web_sys::console::error_1(&line.into()),
                log::Level::Warn => web_sys::console::warn_1(&line.into()),
                _ => web_sys::console::log_1(&line.into()),
            }
        }
    }
    fn flush(&self) {}
}

static LOGGER: ConsoleLog = ConsoleLog;

fn param(query: &str, key: &str) -> Option<String> {
    query
        .trim_start_matches(['?', '#'])
        .split('&')
        .find_map(|kv| {
            let mut it = kv.splitn(2, '=');
            (it.next() == Some(key)).then(|| it.next().unwrap_or("").to_string())
        })
}

/// Set (in `localStorage`) to `local` when the user opted into persistent
/// token storage with `#remember=local`.
const MODE_KEY: &str = "thegn.remember";

fn session_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok().flatten()
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn local_mode() -> bool {
    local_storage()
        .and_then(|s| s.get_item(MODE_KEY).ok().flatten())
        .as_deref()
        == Some("local")
}

/// Session storage is the default. `#remember=local` explicitly opts into
/// persistent local storage; the choice sits in session storage across the
/// reloads and future tabs.
fn apply_remember(hash: &str) {
    if param(hash, "remember").as_deref() == Some("local")
        && let Some(s) = local_storage()
    {
        // best-effort: without storage the page simply keeps the token in memory.
        let _ = s.set_item(MODE_KEY, "local");
    }
}

fn storage() -> Option<web_sys::Storage> {
    if local_mode() {
        local_storage()
    } else {
        session_storage()
    }
}

fn token_key(origin: &str) -> String {
    format!("thegn.token:{origin}")
}

fn pending_key(origin: &str) -> String {
    format!("thegn.pending:{origin}")
}

fn layout_key(origin: &str) -> String {
    crate::app::session::layout_storage_key(origin)
}

/// `localStorage`, or why it cannot be used (private mode, blocked site data).
fn layout_storage() -> Result<web_sys::Storage, String> {
    let window = web_sys::window().ok_or_else(|| "no window".to_string())?;
    match window.local_storage() {
        Ok(Some(s)) => Ok(s),
        Ok(None) => Err("browser storage is unavailable: the layout will not be remembered".into()),
        Err(_) => Err("browser storage is blocked: the layout will not be remembered".into()),
    }
}

/// Load the layout for this daemon only. The token is never part of its key.
/// `Ok(None)`: nothing saved (or a document too large to trust);
/// `Err`: storage could not be read, with a sentence for the user.
pub(crate) fn load_session(origin: &str) -> Result<Option<String>, String> {
    let storage = layout_storage()?;
    let doc = storage.get_item(&layout_key(origin)).map_err(|_| {
        "browser storage could not be read: the saved layout was not restored".to_string()
    })?;
    Ok(doc.filter(|doc| {
        let fits = doc.len() <= crate::app::session::MAX_PERSISTED_SESSION_BYTES;
        if !fits {
            log::warn!("the saved layout is too large; ignoring it");
        }
        fits
    }))
}

/// Save the desktop-compatible session document under the paired daemon key.
/// `Err` is a sentence for the user (the caller reports it once).
pub(crate) fn save_session(origin: &str, doc: &str) -> Result<(), String> {
    let Some(doc) = crate::app::session::storable_session_document(false, doc) else {
        return Err("the layout is too large to remember and was not saved".into());
    };
    layout_storage()?
        .set_item(&layout_key(origin), doc)
        .map_err(|_| {
            "browser storage refused the layout (full or blocked): it will not be remembered"
                .to_string()
        })
}

fn forget_layout(origin: &str) {
    for s in [session_storage(), local_storage()].into_iter().flatten() {
        // best-effort: a storage failure must not block forgetting credentials.
        let _ = s.remove_item(&layout_key(origin));
    }
}

const LAST_API: &str = "thegn.api";

/// Remember a redeemed token for `origin`.
pub fn store_token(origin: &str, token: &str) {
    if let Some(s) = storage() {
        // best-effort: private browsing may refuse storage; the session
        // still works until the page closes.
        let _ = s.set_item(&token_key(origin), token);
        let _ = s.set_item(LAST_API, origin);
    }
}

/// Drop `origin`'s token (the daemon definitively refused it).
pub fn forget_token(origin: &str) {
    forget_layout(origin);
    for s in [session_storage(), local_storage()].into_iter().flatten() {
        // best-effort: remove credentials from both stores after revocation.
        let _ = s.remove_item(&token_key(origin));
        let _ = s.remove_item(&pending_key(origin));
    }
}

fn legacy_credential_key(key: &str) -> bool {
    key.starts_with("thegn.token:") || key.starts_with("thegn.pending:")
}

fn purge_legacy_credentials() {
    if local_mode() {
        return;
    }
    let Some(s) = local_storage() else { return };
    let mut keys = Vec::new();
    for i in 0..s.length().unwrap_or(0) {
        // best-effort: an inaccessible storage key is already unusable.
        if let Some(key) = s.key(i).ok().flatten()
            && legacy_credential_key(&key)
        {
            keys.push(key);
        }
    }
    for key in keys {
        // best-effort: old builds stored bearer credentials persistently.
        let _ = s.remove_item(&key);
    }
}

/// Remember that `origin`'s token is waiting for operator approval, so a
/// reload keeps waiting instead of treating the 401 as a revocation.
pub fn mark_pending(origin: &str) {
    if let Some(s) = storage() {
        // best-effort: as above.
        let _ = s.set_item(&pending_key(origin), "1");
    }
}

/// The token works: it is no longer waiting for approval.
pub fn clear_pending(origin: &str) {
    if let Some(s) = storage() {
        // best-effort: as above.
        let _ = s.remove_item(&pending_key(origin));
    }
}

fn is_pending(origin: &str) -> bool {
    storage()
        .and_then(|s| s.get_item(&pending_key(origin)).ok().flatten())
        .is_some()
}

fn stored_token(origin: &str) -> Option<String> {
    storage()?
        .get_item(&token_key(origin))
        .ok()
        .flatten()
        .filter(|t| !t.is_empty())
}

/// Remove the spent pairing code from the address bar.
pub fn strip_fragment() {
    if let Some(w) = web_sys::window()
        && let Ok(h) = w.history()
    {
        let loc = w.location();
        let clean = format!(
            "{}{}",
            loc.pathname().unwrap_or_default(),
            loc.search().unwrap_or_default()
        );
        // best-effort: the code is single-use anyway.
        let _ = h.replace_state_with_url(&JsValue::NULL, "", Some(&clean));
    }
}

/// Show `text` in the page's `#status` box (`error` styles it red).
pub fn page_status(text: &str, error: bool) {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    if let Some(el) = doc.get_element_by_id("status") {
        el.set_text_content(Some(text));
        // best-effort: purely cosmetic.
        let _ = el.set_attribute("class", if error { "error" } else { "info" });
    }
}

/// Hide the `#status` box (the canvas is up).
pub fn page_status_clear() {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    if let Some(el) = doc.get_element_by_id("status") {
        // best-effort: purely cosmetic.
        let _ = el.set_attribute("class", "hidden");
    }
}

/// Report a fatal startup error on the page and the console.
pub fn fatal(msg: &str) {
    web_sys::console::error_1(&format!("thegn-gui: {msg}").into());
    page_status(&format!("thegn-gui failed to start: {msg}"), true);
}

/// `navigator.clipboard.readText()`; `Err` with a short reason when the
/// browser refuses (no permission, no user gesture, insecure context).
pub async fn read_clipboard() -> Result<String, String> {
    let nav = web_sys::window().ok_or("no window")?.navigator();
    let clip = js_sys::Reflect::get(&nav, &"clipboard".into()).map_err(|_| "no clipboard API")?;
    if clip.is_undefined() {
        return Err("no clipboard API (needs a secure context)".into());
    }
    let read = js_sys::Reflect::get(&clip, &"readText".into()).map_err(|_| "no readText")?;
    let read: js_sys::Function = read.dyn_into().map_err(|_| "readText is not a function")?;
    let promise: js_sys::Promise = read
        .call0(&clip)
        .map_err(|e| format!("{e:?}"))?
        .dyn_into()
        .map_err(|_| "not a promise")?;
    match wasm_bindgen_futures::JsFuture::from(promise).await {
        Ok(v) => v
            .as_string()
            .ok_or_else(|| "clipboard did not hold text".to_string()),
        Err(e) => Err(js_sys::Reflect::get(&e, &"message".into())
            .ok()
            .and_then(|m| m.as_string())
            .unwrap_or_else(|| "permission denied".into())),
    }
}

/// The help pages the bundle does not embed: `help-pages.txt` beside the page
/// (built by `gui/web/build.sh`), same-origin so the CSP's `connect-src 'self'`
/// covers it. The answer is size-bounded before it is read as text, and cut to
/// pages by [`crate::surfaces::help_pages::parse_bundle`].
pub async fn fetch_help() -> Result<Vec<String>, String> {
    // A browser may refuse a fetch for any reason; every failure is a message.
    const MAX_BYTES: usize = 2 * 1024 * 1024;
    let window = web_sys::window().ok_or("no window")?;
    let fetch = js_sys::Reflect::get(&window, &"fetch".into()).map_err(|_| "no fetch")?;
    let fetch: js_sys::Function = fetch.dyn_into().map_err(|_| "fetch is not a function")?;
    let promise: js_sys::Promise = fetch
        .call1(&window, &"help-pages.txt".into())
        .map_err(|e| format!("{e:?}"))?
        .dyn_into()
        .map_err(|_| "not a promise")?;
    let response = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let get = |name: &str| js_sys::Reflect::get(&response, &name.into()).ok();
    if get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let status = get("status").and_then(|v| v.as_f64()).unwrap_or(0.0);
        return Err(format!("the server answered {status}"));
    }
    let text = get("text")
        .and_then(|f| f.dyn_into::<js_sys::Function>().ok())
        .ok_or("the response has no text()")?;
    let promise: js_sys::Promise = text
        .call0(&response)
        .map_err(|e| format!("{e:?}"))?
        .dyn_into()
        .map_err(|_| "not a promise")?;
    let text = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(|e| format!("{e:?}"))?
        .as_string()
        .ok_or("the help bundle was not text")?;
    if text.len() > MAX_BYTES {
        return Err(format!(
            "the help bundle is {} bytes; the limit is {MAX_BYTES}",
            text.len()
        ));
    }
    crate::surfaces::help_pages::parse_bundle(&text)
}

/// Decide demo vs live from the URL and storage.
fn connection() -> (Option<WebLive>, Option<String>) {
    let Some(w) = web_sys::window() else {
        return (None, Some("no window".into()));
    };
    let loc = w.location();
    let hash = loc.hash().unwrap_or_default();
    let query = loc.search().unwrap_or_default();
    let page_origin = loc.origin().unwrap_or_default();
    apply_remember(&hash);
    purge_legacy_credentials();
    if param(&hash, "demo").is_some() || param(&query, "demo").is_some() {
        return (None, Some("Demo mode: fake data, no daemon.".into()));
    }
    if let Some(link) = PairingLink::from_fragment(&hash) {
        let page = WebOrigin::parse(&page_origin).ok();
        let Some(target) = link.api.clone().or_else(|| page.clone()) else {
            return (None, Some("This page has no http(s) origin: a pairing link must name the daemon with &api=<origin>.".into()));
        };
        let remembered = storage()
            .and_then(|s| s.get_item(LAST_API).ok().flatten())
            .and_then(|o| WebOrigin::parse(&o).ok());
        // An origin the user never chose must be confirmed before the code
        // is sent, and before it can become the remembered default.
        let confirm = match decide_pairing(page.as_ref(), remembered.as_ref(), &target) {
            PairDecision::Proceed(_) => None,
            PairDecision::Confirm(prompt) => Some(prompt),
        };
        return (
            Some(WebLive {
                origin: target.origin(),
                token: None,
                pair_code: Some(link.code),
                confirm,
                pending: false,
            }),
            None,
        );
    }
    // A detach in this tab: land on the demo with the way back, once.
    if let Some(s) = session_storage() {
        let flag = s.get_item(DETACHED_KEY).ok().flatten();
        if crate::detach::landed_after_detach(flag.as_deref()) {
            // best-effort: the flag is one-shot; a failed removal only means
            // one more landing.
            let _ = s.remove_item(DETACHED_KEY);
            return (None, Some(crate::detach::DETACHED_BANNER.into()));
        }
    }
    let origin = param(&query, "api")
        .or_else(|| storage().and_then(|s| s.get_item(LAST_API).ok().flatten()))
        .unwrap_or(page_origin);
    match stored_token(&origin) {
        Some(token) => {
            let pending = is_pending(&origin);
            (Some(WebLive { origin, token: Some(token), pair_code: None, confirm: None, pending }), None)
        }
        None => (
            None,
            Some("Demo mode — no daemon paired. Open a pairing link (#pair=…&api=…) from `thegn pair` to connect.".into()),
        ),
    }
}

/// Detach in the browser: drop the connection and return to the landing
/// state. The daemon is told nothing, so its sessions keep running; the page
/// reloads (closing the socket) and the next start shows the demo with a
/// banner (see [`crate::detach`]).
pub fn detach(origin: Option<&str>) {
    let Some(w) = web_sys::window() else { return };
    if let Some(origin) = origin {
        forget_layout(origin);
    }
    if let Some(s) = session_storage() {
        // best-effort: without storage the reload simply reconnects.
        let _ = s.set_item(DETACHED_KEY, "1");
    }
    // best-effort: a refused reload leaves the page as it was.
    let _ = w.location().reload();
}

/// `localStorage["thegn.config"]` (a JSON object, see `ClientConfig`), with the
/// keyboard flags of the URL fragment layered on top. A bad stored document is
/// reported and ignored: the page must still start.
fn client_config(hash: &str) -> crate::shell::ClientConfig {
    use crate::shell::ClientConfig;
    let stored = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .and_then(|s| s.get_item("thegn.config").ok().flatten());
    let base = match stored.map(|j| ClientConfig::from_json(&j)) {
        Some(Ok(c)) => c,
        Some(Err(e)) => {
            log::warn!("localStorage thegn.config: {e}");
            ClientConfig::default()
        }
        None => ClientConfig::default(),
    };
    let mut cfg = base.with_fragment(hash.trim_start_matches('#'));
    // Pick up browser accessibility preferences on startup.
    cfg.reduced_motion |= web_sys::window()
        .and_then(|w| {
            w.match_media("(prefers-reduced-motion: reduce)")
                .ok()
                .flatten()
        })
        .is_some_and(|m| m.matches());
    cfg.high_contrast |= web_sys::window()
        .and_then(|w| w.match_media("(prefers-contrast: more)").ok().flatten())
        .is_some_and(|m| m.matches())
        || web_sys::window()
            .and_then(|w| w.match_media("(forced-colors: active)").ok().flatten())
            .is_some_and(|m| m.matches());
    cfg
}

/// Save the settings: `localStorage["thegn.config"]`, where [`client_config`]
/// reads them back.
pub(crate) fn save_config(json: &str) -> Result<(), String> {
    let s = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .ok_or("localStorage is unavailable")?;
    s.set_item("thegn.config", json)
        .map_err(|_| "localStorage refused the write".to_string())
}

/// Update only setup progress in stored config so URL overrides stay transient.
pub(crate) fn save_setup_progress(cfg: &crate::shell::ClientConfig) -> Result<(), String> {
    let storage = web_sys::window()
        .and_then(|w| w.local_storage().ok().flatten())
        .ok_or("localStorage is unavailable")?;
    let stored = storage
        .get_item("thegn.config")
        .map_err(|_| "localStorage refused the read".to_string())?;
    let mut value = match stored {
        Some(json) => serde_json::from_str::<serde_json::Value>(&json)
            .map_err(|e| format!("stored config is invalid: {e}"))?,
        None => serde_json::json!({}),
    };
    let object = value
        .as_object_mut()
        .ok_or("stored config is not an object")?;
    if cfg.setup_step == 0 {
        object.remove("setup_step");
    } else {
        object.insert("setup_step".into(), cfg.setup_step.into());
    }
    if cfg.setup_complete {
        object.insert("setup_complete".into(), true.into());
    } else {
        object.remove("setup_complete");
    }
    if cfg.setup_started {
        object.insert("setup_started".into(), true.into());
    } else {
        object.remove("setup_started");
    }
    if cfg.setup_run_complete {
        object.insert("setup_run_complete".into(), true.into());
    } else {
        object.remove("setup_run_complete");
    }
    if cfg.setup_run_complete {
        object.insert("setup_run_complete".into(), true.into());
    } else {
        object.remove("setup_run_complete");
    }
    storage
        .set_item("thegn.config", &value.to_string())
        .map_err(|_| "localStorage refused the write".to_string())
}

/// Start the app in the page.
#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    console_error_panic_hook::set_once();
    // best-effort: a second call (hot reload) keeps the first logger.
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Info);
    page_status("starting thegn…", false);
    let query = web_sys::window()
        .and_then(|w| w.location().search().ok())
        .unwrap_or_default();
    // `#tui` (or `?tui`) starts in TUI mode. Read before `connection()`, which
    // may strip the fragment it consumed.
    let tui = web_sys::window()
        .and_then(|w| w.location().hash().ok())
        .is_some_and(|h| param(&h, "tui").is_some())
        || param(&query, "tui").is_some();
    let (web, banner) = connection();
    log::info!(
        "thegn-gui web: {}",
        match &web {
            Some(w) if w.pair_code.is_some() => format!("pairing with {}", w.origin),
            Some(w) => format!("connecting to {}", w.origin),
            None => "demo".to_string(),
        }
    );
    let config = client_config(
        &web_sys::window()
            .and_then(|w| w.location().hash().ok())
            .unwrap_or_default(),
    );
    let opts = Options {
        demo: web.is_none(),
        web,
        web_backend: web_sys::window()
            .and_then(|w| w.location().hash().ok())
            .and_then(|h| param(&h, "backend"))
            .or_else(|| param(&query, "backend")),
        banner,
        session: None,
        interactive: false,
        tui,
        theme: param(&query, "theme"),
        // `#stats` (or `?stats`): show the performance readout from the start.
        log_stats: param(&query, "stats").is_some()
            || web_sys::window()
                .and_then(|w| w.location().hash().ok())
                .is_some_and(|h| param(&h, "stats").is_some()),
        // The query outranks the saved setting.
        latency: match param(&query, "latency").as_deref() {
            Some("low") => LatencyMode::LowLatency,
            Some("power") => LatencyMode::PowerSaver,
            Some("balanced") => LatencyMode::Balanced,
            _ => config.latency.unwrap_or_default(),
        },
        low_power: false,
        allow_software: true,
        config,
        launch_overrides: crate::shell::ClientConfig::default(),
        window: None,
    };
    run(opts).map_err(|e| {
        fatal(&e.to_string());
        JsValue::from_str(&e.to_string())
    })
}
