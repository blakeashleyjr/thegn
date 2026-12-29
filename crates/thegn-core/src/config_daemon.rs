//! `[daemon]` + `[serve]` config — the control-plane sections, split out of
//! `config.rs` (the god-file ratchet) like `config_theme`.
//!
//! `[daemon]` gates the pane daemon (a `thegn daemon` process owning the
//! portable-pty panes so they survive UI exit; on by default). `[serve]`
//! shapes `thegn serve`: remote thin-client listening and the pairing policy.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use crate::config::{config_enum, config_warn};

config_enum! {
    /// Confidentiality boundary for `thegn serve`. `direct` is plaintext and
    /// therefore loopback-only unless the separately named unsafe opt-in is
    /// set. The secure modes keep Thegn's plaintext backend on loopback and
    /// delegate the public encrypted hop to the declared boundary.
    pub enum ServeTopology : "serve transport topology" {
        Direct        = "direct",
        TlsTerminated = "tls-terminated" | "tls_terminated",
        Tunnel        = "tunnel",
    } default = Direct;
}

config_enum! {
    /// Relay policy for the Iroh serve listener. `off` (the default) uses no
    /// relay; `custom` uses the self-hosted `iroh-relay` servers listed in
    /// `relay_urls`; `n0` opts in to n0's public relays, which are third-party
    /// servers that see connection metadata but not content.
    pub enum ServeRelayMode : "serve iroh relay mode" {
        Off    = "off",
        Custom = "custom",
        N0     = "n0",
    } default = Off;
}

config_enum! {
    /// Which Iroh control listener `thegn serve` starts when neither
    /// `--iroh-direct` nor `--iroh-relay` is given. `off` (default): none.
    /// `direct`: direct-only, never relays or lookup. `relay`: uses the
    /// `relay` policy below (dev channel only until M-POL-15).
    pub enum ServeIrohListen : "serve iroh listener" {
        Off    = "off",
        Direct = "direct",
        Relay  = "relay",
    } default = Off;
}

/// Resolved, valid remote-control exposure. One value drives listener setup,
/// advertised URLs, pairing, diagnostics, and all HTTP/WS surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeExposure {
    SafeLoopback,
    TlsTerminated,
    Tunnel,
    UnsafePlaintext,
}

impl ServeExposure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SafeLoopback => "safe-loopback",
            Self::TlsTerminated => "tls-terminated",
            Self::Tunnel => "tunnel",
            Self::UnsafePlaintext => "unsafe-plaintext",
        }
    }
}

/// Validated projection of `[serve]` plus trusted CLI overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeTransportPolicy {
    pub bind: SocketAddr,
    pub exposure: ServeExposure,
    pub advertise_host: String,
    configured_advertise_port: u16,
}

impl ServeTransportPolicy {
    pub fn http_scheme(&self) -> &'static str {
        if self.exposure == ServeExposure::TlsTerminated {
            "https"
        } else {
            "http"
        }
    }

    pub fn websocket_scheme(&self) -> &'static str {
        if self.exposure == ServeExposure::TlsTerminated {
            "wss"
        } else {
            "ws"
        }
    }

    /// Public port, substituting the actual listener port when a direct/tunnel
    /// backend was configured with port zero. TLS termination defaults to 443.
    pub fn advertise_port(&self, actual_bind_port: u16) -> u16 {
        if self.configured_advertise_port != 0 {
            self.configured_advertise_port
        } else if self.exposure == ServeExposure::TlsTerminated {
            443
        } else if self.bind.port() != 0 {
            self.bind.port()
        } else {
            actual_bind_port
        }
    }

    pub fn advertised_origin(&self, actual_bind_port: u16) -> String {
        let host = if self.advertise_host.contains(':') && !self.advertise_host.starts_with('[') {
            format!("[{}]", self.advertise_host)
        } else {
            self.advertise_host.clone()
        };
        format!(
            "{}://{}:{}",
            self.http_scheme(),
            host,
            self.advertise_port(actual_bind_port)
        )
    }
}

/// `[daemon]` — the pane daemon. ON by default: new local center panes route
/// through the daemon and survive quitting the UI (bare `thegn`
/// warm-reattaches them — tmux semantics). `enabled = false` restores plain
/// in-process PTYs that die with the compositor.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct DaemonConfig {
    /// Route new panes through the pane daemon.
    pub enabled: bool,
    /// Control-socket override; empty ⇒ resolved per [`DaemonConfig::socket_path`].
    pub socket: String,
    /// Exit after this long with no live sessions; `0` = never. Ignored by
    /// `thegn serve` — a serving daemon keeps its TCP listener up for thin
    /// clients that have not connected yet, so it never idle-exits.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub idle_exit_secs: u64,
    /// Keep a detached session's PTY warm this long (the relay lease grace);
    /// `0` = never reap — a detached session lives until explicitly killed
    /// (or the machine restarts). `thegn serve` always uses an untimed lease,
    /// regardless of this setting.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub lease_grace_secs: u64,
    /// End a pane after this long of repeated attach-stream sequence gaps;
    /// `0` = never end it (the reconnect backoff still applies).
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub stream_gap_window_secs: u64,
    /// Let the daemon run the headless producers (tracker, PR poll,
    /// mentions, PR queue) so rules and autopilot fire with no UI open
    /// (THE-2208). Off by default; even when on, a producer is armed only
    /// when a rule, autopilot or the PR queue needs it. Read at daemon start.
    /// `thegn serve` drives an enabled PR queue even with this off.
    pub headless_producers: bool,
    /// Seconds without user input before an injected send may enter an unfinished draft.
    #[schemars(range(max = "crate::time_policy::MAX_DURATION_SECS"))]
    pub input_hold_quiet_secs: u64,
    /// Maximum seconds an injected send can wait for a draft to become quiet.
    /// Kept below the control client's long request deadline.
    #[schemars(range(max = "crate::input_hold::MAX_CAP_SECS"))]
    pub input_hold_cap_secs: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            socket: String::new(),
            idle_exit_secs: 1800,
            lease_grace_secs: 0,
            stream_gap_window_secs: 600,
            headless_producers: false,
            input_hold_quiet_secs: 3,
            input_hold_cap_secs: 60,
        }
    }
}

impl DaemonConfig {
    /// Resolve the control-socket path: the explicit `socket` override, else
    /// `$XDG_RUNTIME_DIR/thegn/<state-endpoint-key>/daemon.sock`, else the pure
    /// helper's `<state_dir>/run/daemon.sock` fallback. The host relocates that
    /// fallback into a vetted private runtime directory, or a private `/tmp`
    /// path, when possible; if neither can be secured, panes run in-process.
    /// Pure: env is injected.
    pub fn socket_path(&self, runtime_dir: Option<&str>, state_dir: &std::path::Path) -> PathBuf {
        if !self.socket.is_empty() {
            return PathBuf::from(&self.socket);
        }
        match runtime_dir.filter(|d| !d.is_empty()) {
            Some(run) => PathBuf::from(run)
                .join("thegn")
                .join(state_endpoint_key(state_dir))
                .join("daemon.sock"),
            None => state_dir.join("run").join("daemon.sock"),
        }
    }
}

/// Pre-relocation endpoint used only to discover a daemon from an older
/// release. New startup code must not bind this path.
pub fn legacy_socket_path(state_dir: &std::path::Path) -> PathBuf {
    state_dir.join("run").join("daemon.sock")
}

/// Former shared runtime-dir endpoint, used only to clean up a stale socket
/// after upgrading. New daemon startup must never bind this path.
pub fn legacy_runtime_socket_path(runtime_dir: Option<&str>) -> Option<PathBuf> {
    runtime_dir
        .filter(|dir| !dir.is_empty())
        .map(|run| PathBuf::from(run).join("thegn").join("daemon.sock"))
}

/// Longest usable unix-socket path for the platform, in bytes.
///
/// `sockaddr_un.sun_path` is 104 bytes on macOS/BSD and 108 on Linux, and the
/// path must leave room for the NUL — so the usable maximum is one less. std
/// checks this *itself* before the syscall and returns a bare `InvalidInput`
/// ("path must be shorter than SUN_LEN"), which names neither the limit nor the
/// offending path, so callers that want a usable diagnostic must pre-check.
///
/// Keyed on `linux` rather than `macos` deliberately: Linux is the outlier at
/// 108: macOS, the BSDs and illumos all use 104, so anything not-Linux takes the
/// tighter bound and an unrecognised unix errs toward caution instead of
/// promising 4 bytes it may not have.
///
/// The platform is an argument, not a `cfg!`, so both arms stay unit-testable on
/// one host — the same idiom as `thegn_svc::ipc::IpcEndpoint::classify`. Callers
/// pass `cfg!(target_os = ...)`; core carries no `libc` dependency to read
/// `sun_path` at runtime.
pub const fn max_socket_path_len(linux: bool) -> usize {
    if linux { 107 } else { 103 }
}

/// Versioned, lossless identity for a daemon state path. Unix paths are hashed
/// from raw `OsStr` bytes; Windows paths use Rust's encoded UTF-16/WTF-8 form.
/// The versioned domain keeps this identity separate from unrelated SHA-256
/// uses. The full SHA-256 digest provides 256 bits of identity.
pub fn state_scope_identity(state_dir: &Path) -> String {
    format!("v1-{}", state_path_digest(state_dir))
}

/// The 128-bit endpoint key derived from the same versioned state-path digest
/// used by [`state_scope_identity`].
pub fn state_endpoint_key(state_dir: &Path) -> String {
    state_path_digest(state_dir)[..32].to_string()
}

fn state_path_digest(path: &Path) -> String {
    let mut digest = Sha256::new();
    digest.update(b"thegn/daemon-scope/v1\0");
    digest.update(path.as_os_str().as_encoded_bytes());
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("")
}

/// A short control-socket path under `short_dir`, standing in for a path that
/// does not fit `sun_path`. `path` may be either a state directory or the
/// natural socket path, depending on the caller. Its 128-bit key is derived
/// from lossless encoded path bytes, so invalid Unix path bytes remain distinct.
pub fn short_socket_path(short_dir: &Path, path: &Path) -> PathBuf {
    let key = state_endpoint_key(path);
    short_dir.join(format!("thegn-{key}.sock"))
}

/// Pick the control-socket path to actually use.
///
/// `natural` wins whenever it fits — so nothing moves for the overwhelming
/// majority, and no existing daemon is stranded. Only an over-long path falls
/// back to `short_dir`, and only if that genuinely fits; otherwise `natural` is
/// returned unchanged and the caller's length check degrades as before. Pure:
/// the caller resolves and vets `short_dir` from the ambient environment.
pub fn resolve_socket_path(
    natural: PathBuf,
    short_dir: Option<&std::path::Path>,
    max: usize,
    windows: bool,
) -> PathBuf {
    if check_socket_path_len(&natural, max, windows).is_ok() {
        return natural;
    }
    match short_dir.map(|d| short_socket_path(d, &natural)) {
        Some(short) if check_socket_path_len(&short, max, windows).is_ok() => short,
        _ => natural,
    }
}

/// Why a control-socket path can't be bound. Carries the numbers so the message
/// can state them rather than leaving the user to count bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketPathTooLong {
    pub len: usize,
    pub max: usize,
}

/// Check a resolved control-socket path against the platform limit.
///
/// Windows is exempt: its endpoints are named pipes derived by hashing this
/// path (`ipc::pipe_name_for_path`), which is length-immune by construction —
/// the very protection the unix side lacks.
pub fn check_socket_path_len(
    path: &std::path::Path,
    max: usize,
    windows: bool,
) -> Result<(), SocketPathTooLong> {
    if windows {
        return Ok(());
    }
    // Bytes, not chars: `sun_path` is a byte buffer, so a non-ASCII path costs
    // more than its character count suggests.
    let len = path.as_os_str().as_encoded_bytes().len();
    if len > max {
        return Err(SocketPathTooLong { len, max });
    }
    Ok(())
}

/// `[serve.iroh]` — listener selection and relay policy for the Iroh
/// listener. Global user config only: repo overlays have no `[serve]` surface.
/// Validated by `config validate`; `listen` picks the listener and `relay` /
/// `relay_urls` are read in relay mode.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ServeIrohConfig {
    /// Listener started when no `--iroh-direct` or `--iroh-relay` flag is
    /// given. Explicit flags take precedence.
    pub listen: ServeIrohListen,
    /// `off` (default): no relay. `custom`: the self-hosted `iroh-relay`
    /// servers in `relay_urls`. `n0`: n0's public relays — third-party servers
    /// that see connection metadata (endpoints, IP addresses, timing, volume)
    /// but not content, which stays end-to-end encrypted.
    pub relay: ServeRelayMode,
    /// Self-hosted relay URLs for `relay = "custom"`, each `https://host[:port]`
    /// with no path beyond `/`, no query, no fragment and no credentials.
    /// Required (non-empty) for `custom`; must be empty for `n0`; ignored with
    /// a warning for `off`.
    pub relay_urls: Vec<String>,
}

/// Errors and warnings from [`ServeIrohConfig::diagnostics`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeIrohDiagnostics {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl ServeIrohConfig {
    /// Validate the relay policy. Pure; `config validate` surfaces the result.
    /// Each bad `relay_urls` entry is reported separately, by index.
    pub fn diagnostics(&self) -> ServeIrohDiagnostics {
        let mut out = ServeIrohDiagnostics::default();
        match self.relay {
            ServeRelayMode::Off => {
                if !self.relay_urls.is_empty() {
                    out.warnings.push(
                        "serve.iroh.relay_urls is ignored while relay = \"off\"; set relay = \"custom\" to use them"
                            .to_string(),
                    );
                }
            }
            ServeRelayMode::N0 => {
                if !self.relay_urls.is_empty() {
                    out.errors.push(
                        "serve.iroh.relay_urls must be empty when relay = \"n0\" (ambiguous: n0's public relays or your own?); use relay = \"custom\" for self-hosted relays"
                            .to_string(),
                    );
                }
            }
            ServeRelayMode::Custom => {
                if self.relay_urls.is_empty() {
                    out.errors.push(
                        "serve.iroh.relay = \"custom\" requires at least one https:// URL in relay_urls"
                            .to_string(),
                    );
                }
                for (index, raw) in self.relay_urls.iter().enumerate() {
                    if let Err(reason) = validate_relay_url(raw) {
                        out.errors
                            .push(format!("serve.iroh.relay_urls[{index}] {reason}"));
                    }
                }
            }
        }
        out
    }
}

/// Check one self-hosted relay URL: `https://host[:port]` with nothing else.
pub(crate) fn validate_relay_url(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() || raw.trim() != raw {
        return Err("must not be empty or padded");
    }
    // The URL parser silently drops tabs and line breaks anywhere in its
    // input, so `https://relay.ex\tample` would otherwise validate as a host
    // the user never wrote.
    if raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("is not a valid URL");
    }
    if !raw.contains("://") {
        return Err("is not a valid URL");
    }
    if !raw
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
    {
        return Err("must use https");
    }
    let authority = raw
        .split_once("://")
        .map(|(_, authority)| authority.split(['/', '?', '#']).next().unwrap_or_default())
        .unwrap_or_default();
    if authority.contains('@') {
        return Err("must not carry credentials");
    }
    let suffix = raw
        .split_once("://")
        .map(|(_, suffix)| suffix)
        .unwrap_or_default();
    let after_authority = suffix.strip_prefix(authority).unwrap_or_default();
    // Only the path part counts here: `/?q` and `/#f` are a bare root path
    // with a query or fragment, which the parsed checks below name.
    let path = after_authority.split(['?', '#']).next().unwrap_or_default();
    if !path.is_empty() && path != "/" {
        return Err("must not have a path");
    }
    let url = url::Url::parse(raw).map_err(|_| "is not a valid URL")?;
    if url.scheme() != "https" {
        return Err("must use https");
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("must have a host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("must not carry credentials");
    }
    if url.path() != "/" {
        return Err("must not have a path");
    }
    if url.query().is_some() {
        return Err("must not have a query");
    }
    if url.fragment().is_some() {
        return Err("must not have a fragment");
    }
    Ok(())
}

/// `[serve]` — remote thin-client serving + pairing policy for `thegn serve`.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ServeConfig {
    /// Default TCP bind for `thegn serve` (overridable with `--bind`). Loopback
    /// by default — the control plane carries full PTY I/O over plaintext HTTP.
    /// A non-loopback direct bind is rejected unless the dedicated unsafe opt-in
    /// is set; secure remote topologies keep this backend on loopback.
    pub bind: String,
    /// Optional bind for an isolated, unauthenticated health probe listener.
    /// Empty (the default) disables it. When set, the listener serves only
    /// `GET /health` (liveness) and `GET /ready` (readiness of the state
    /// database, daemon admission, and configured Iroh relay) and never shares
    /// the control API, browser bundle, or pairing routes. Bind it only on a
    /// private network such as a Fly 6PN address.
    pub health_bind: String,
    /// Public confidentiality topology. `direct` is plaintext and normally
    /// loopback-only. `tls-terminated` and `tunnel` require Thegn's backend to
    /// remain loopback so an arbitrary network peer cannot impersonate the
    /// declared boundary.
    pub topology: ServeTopology,
    /// Host clients actually dial. Required for a declared TLS terminator or
    /// tunnel; optional for direct mode, where the concrete bind IP is used.
    /// This is host-only (no scheme, path, credentials, query, or fragment).
    pub advertise_host: String,
    /// Port clients actually dial. Zero derives the backend port, except that
    /// TLS termination defaults to 443.
    pub advertise_port: u16,
    /// Explicit escape hatch for plaintext on a non-loopback address. This is
    /// a global user config / CLI authority only: repo overlays have no
    /// `[serve]` surface and cannot set it. Never implied by `bind`.
    pub unsafe_allow_plaintext_non_loopback: bool,
    /// Redeemed pairings wait for in-app / `thegn pair approve` approval
    /// instead of auto-approving (possession of the single-use URL is the
    /// credential by default).
    pub require_approval: bool,
    /// Unix-socket peers get implicit admin only when native peer credentials
    /// report the daemon's effective uid. The socket is also created owner-only
    /// (0600) in a 0700 run-dir; hardening failure aborts startup while this is
    /// enabled. Set false to require ordinary scoped tokens on every request,
    /// including Unix sockets (the portability escape hatch). TCP always
    /// requires tokens.
    pub local_admin: bool,
    /// Cross-origin allowlist for browser-hosted thin clients. Empty (the
    /// default) means NO cross-origin access — a browser script from another
    /// origin gets no CORS grant and its `/v1` fetch is blocked, while
    /// non-browser clients are unaffected. Each entry is an exact origin
    /// (`https://gui.example.com`); a wildcard `*` is rejected at
    /// `config validate` (a bearer-token API must never pair `*` with
    /// credentialed fetch). A browser client is otherwise an ordinary paired
    /// thin client — it presents a `tgc1_` token and answers to the same
    /// `required_scope` table; there is no cookie/session or second auth path.
    pub cors_origins: Vec<String>,
    /// Optional directory containing the static browser client bundle served
    /// by `thegn serve`. Empty serves nothing, unless the server image supplies
    /// its packaged bundle as a fallback; `off` disables serving even then.
    /// Invalid paths refuse startup rather than silently leaving the browser
    /// client broken.
    pub browser_bundle_dir: String,
    /// Sliding idle window in days for paired-device (phone) tokens.
    pub device_token_idle_days: u32,
    /// Hard lifetime in days for paired-device (phone) tokens, measured from
    /// creation.
    pub device_token_max_days: u32,
    /// `[serve.iroh]` — Iroh relay policy: `off` is the default, while `custom`
    /// selects self-hosted relays and `n0` opts into n0's public relays.
    pub iroh: ServeIrohConfig,
}

impl Default for ServeConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:5380".into(),
            health_bind: String::new(),
            topology: ServeTopology::Direct,
            advertise_host: String::new(),
            advertise_port: 0,
            unsafe_allow_plaintext_non_loopback: false,
            require_approval: false,
            local_admin: true,
            cors_origins: Vec::new(),
            browser_bundle_dir: String::new(),
            device_token_idle_days: 30,
            device_token_max_days: 90,
            iroh: ServeIrohConfig::default(),
        }
    }
}

impl ServeConfig {
    /// Validate the idle window and hard lifetime for paired-device tokens.
    pub fn device_token_errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if !(1..=365).contains(&self.device_token_max_days) {
            errors.push(format!(
                "serve.device_token_max_days must be between 1 and 365 (got {})",
                self.device_token_max_days
            ));
        }
        if self.device_token_idle_days == 0
            || self.device_token_idle_days > self.device_token_max_days
        {
            errors.push(format!(
                "serve.device_token_idle_days must be between 1 and device_token_max_days ({}) (got {})",
                self.device_token_max_days, self.device_token_idle_days
            ));
        }
        errors
    }

    /// Parse `[serve] health_bind` as a numeric IP:port. Empty disables the
    /// health probe listener.
    pub fn health_bind_addr(&self) -> Result<Option<SocketAddr>, String> {
        let raw = self.health_bind.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        raw.parse::<SocketAddr>().map(Some).map_err(|_| {
            format!(
                "serve.health_bind must be a numeric IP:port so the probe listener is unambiguous (found {raw:?})"
            )
        })
    }

    /// Resolve the common confidentiality policy. `unsafe_cli` is the
    /// dedicated trusted command-line opt-in; a bind override alone cannot
    /// widen plaintext exposure.
    pub fn resolve_transport(
        &self,
        bind_override: Option<&str>,
        unsafe_cli: bool,
    ) -> Result<ServeTransportPolicy, String> {
        let bind_text = bind_override.unwrap_or(&self.bind);
        let bind = bind_text.parse::<SocketAddr>().map_err(|_| {
            format!(
                "serve.bind must be a numeric IP:port so loopback policy is unambiguous (found {bind_text:?})"
            )
        })?;
        let unsafe_allowed = self.unsafe_allow_plaintext_non_loopback || unsafe_cli;
        if self.topology != ServeTopology::Direct && unsafe_allowed {
            return Err(
                "serve.unsafe_allow_plaintext_non_loopback applies only to topology = \"direct\"; remove it from a secure topology"
                    .into(),
            );
        }
        if self.topology != ServeTopology::Direct && !bind.ip().is_loopback() {
            return Err(format!(
                "serve.topology = {:?} requires a loopback backend bind; use 127.0.0.1:PORT or [::1]:PORT so only the declared terminator/tunnel reaches plaintext",
                self.topology.as_str()
            ));
        }
        if self.topology == ServeTopology::Direct && !bind.ip().is_loopback() && !unsafe_allowed {
            return Err(
                "plaintext non-loopback control exposure is refused; keep serve.bind on loopback, select topology = \"tls-terminated\" or \"tunnel\", or explicitly set unsafe_allow_plaintext_non_loopback = true"
                    .into(),
            );
        }
        if self.topology != ServeTopology::Direct && self.advertise_host.trim().is_empty() {
            return Err(format!(
                "serve.advertise_host is required for topology = {:?}; set the host clients reach through that boundary",
                self.topology.as_str()
            ));
        }
        let advertise_host = if self.advertise_host.trim().is_empty() {
            if bind.ip().is_unspecified() {
                return Err(
                    "serve.advertise_host is required when bind uses an unspecified address".into(),
                );
            }
            bind.ip().to_string()
        } else {
            validate_advertise_host(&self.advertise_host)?;
            self.advertise_host.trim().to_string()
        };
        if self.topology == ServeTopology::Direct
            && bind.ip().is_loopback()
            && !is_loopback_advertise_host(&advertise_host)
        {
            return Err(
                "topology = \"direct\" with a loopback backend may advertise only a loopback IP or localhost name; select \"tls-terminated\" or \"tunnel\" before advertising a remote host"
                    .into(),
            );
        }
        let exposure = match self.topology {
            ServeTopology::Direct if bind.ip().is_loopback() => ServeExposure::SafeLoopback,
            ServeTopology::Direct => ServeExposure::UnsafePlaintext,
            ServeTopology::TlsTerminated => ServeExposure::TlsTerminated,
            ServeTopology::Tunnel => ServeExposure::Tunnel,
        };
        Ok(ServeTransportPolicy {
            bind,
            exposure,
            advertise_host,
            configured_advertise_port: self.advertise_port,
        })
    }
}

fn is_loopback_advertise_host(host: &str) -> bool {
    let host = host.trim();
    let literal = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    // A fully-qualified name may end in the root dot (`localhost.`), which the
    // host validator accepts; it names the same loopback host.
    let name = literal.strip_suffix('.').unwrap_or(literal);
    literal
        .parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback())
        || name.eq_ignore_ascii_case("localhost")
        || name.to_ascii_lowercase().ends_with(".localhost")
}

fn validate_advertise_host(host: &str) -> Result<(), String> {
    crate::control::validate_control_host(host)
        .map_err(|reason| format!("serve.advertise_host {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn daemon_defaults_are_on_never_reap_and_idle_bounded() {
        let d = DaemonConfig::default();
        assert!(d.enabled, "persistence is the default (tmux semantics)");
        assert!(d.socket.is_empty());
        assert_eq!(d.idle_exit_secs, 1800, "an EMPTY daemon still exits");
        assert_eq!(
            d.lease_grace_secs, 0,
            "0 = never reap: a detached session lives until killed"
        );
        assert_eq!(d.stream_gap_window_secs, 600);
        assert!(!d.headless_producers, "headless producers are opt-in");
        assert_eq!(d.input_hold_quiet_secs, 3);
        assert_eq!(d.input_hold_cap_secs, 60);
    }

    #[test]
    fn headless_producers_parses() {
        let config =
            toml::from_str::<crate::config::Config>("[daemon]\nheadless_producers = true\n")
                .unwrap();
        assert!(config.daemon.headless_producers);
        assert!(!crate::config::Config::default().daemon.headless_producers);
    }

    #[test]
    fn input_hold_delays_parse_from_daemon_config() {
        let config = toml::from_str::<crate::config::Config>(
            "[daemon]\ninput_hold_quiet_secs = 5\ninput_hold_cap_secs = 90\n",
        )
        .unwrap();
        assert_eq!(config.daemon.input_hold_quiet_secs, 5);
        assert_eq!(config.daemon.input_hold_cap_secs, 90);
    }

    #[test]
    fn stream_gap_window_can_be_disabled() {
        let config =
            toml::from_str::<crate::config::Config>("[daemon]\nstream_gap_window_secs = 0\n")
                .unwrap();
        assert_eq!(config.daemon.stream_gap_window_secs, 0);
    }

    #[test]
    fn socket_path_resolution_order() {
        let state = Path::new("/state/thegn");
        // Explicit override wins over everything.
        let d = DaemonConfig {
            socket: "/tmp/custom.sock".into(),
            ..Default::default()
        };
        assert_eq!(
            d.socket_path(Some("/run/user/1000"), state),
            PathBuf::from("/tmp/custom.sock")
        );
        // XDG_RUNTIME_DIR next.
        let d = DaemonConfig::default();
        assert_eq!(
            d.socket_path(Some("/run/user/1000"), state),
            PathBuf::from("/run/user/1000/thegn")
                .join(state_endpoint_key(state))
                .join("daemon.sock")
        );
        // State-dir fallback (isolated XDG_STATE_HOME ⇒ isolated daemon).
        assert_eq!(
            d.socket_path(None, state),
            PathBuf::from("/state/thegn/run/daemon.sock")
        );
        // Empty runtime dir counts as absent.
        assert_eq!(
            d.socket_path(Some(""), state),
            PathBuf::from("/state/thegn/run/daemon.sock")
        );
    }

    #[test]
    fn thegn_state_dir_keys_the_socket_even_when_xdg_names_another_instance() {
        let daemon = DaemonConfig::default();
        let socket = |thegn_state_dir: Option<&'static str>| {
            let env = move |key: &str| match key {
                "THEGN_STATE_DIR" => thegn_state_dir.map(std::ffi::OsString::from),
                "XDG_STATE_HOME" => Some(std::ffi::OsString::from("/stable/state")),
                _ => None,
            };
            let state =
                crate::util::xdg_state_home_for(crate::sandbox_backend::HostOs::Linux, &env)
                    .join("thegn");
            daemon.socket_path(Some("/run/user/1000"), &state)
        };
        // XDG stays at stable while THEGN_STATE_DIR selects dev: dev's key.
        assert_ne!(socket(Some("/dev/state")), socket(None));
        assert_eq!(
            socket(Some("/dev/state")),
            daemon.socket_path(
                Some("/run/user/1000"),
                &Path::new("/dev/state").join("thegn")
            )
        );
    }

    #[test]
    fn two_state_roots_under_one_runtime_dir_get_distinct_sockets() {
        let daemon = DaemonConfig::default();
        let first = Path::new("/state/one");
        let second = Path::new("/state/two");
        let first_socket = daemon.socket_path(Some("/run/user/1000"), first);
        let second_socket = daemon.socket_path(Some("/run/user/1000"), second);
        let legacy = legacy_runtime_socket_path(Some("/run/user/1000")).unwrap();
        assert_eq!(legacy, PathBuf::from("/run/user/1000/thegn/daemon.sock"));
        assert_ne!(first_socket, second_socket);
        assert_ne!(first_socket, legacy);
        assert_ne!(second_socket, legacy);
        assert_eq!(legacy_runtime_socket_path(None), None);
        assert_eq!(legacy_runtime_socket_path(Some("")), None);
    }

    #[test]
    fn state_path_identity_is_versioned_lossless_and_stable() {
        let state = Path::new("/state/one");
        let identity = state_scope_identity(state);
        assert_eq!(
            identity,
            "v1-d5540fd295b8113c54acb235599c8d23a3f2dc082010337ea4c3c46b765bf84d"
        );
        assert!(identity.starts_with("v1-"));
        assert_eq!(identity.len(), 67);
        assert_eq!(state_scope_identity(state), identity);
        assert_eq!(state_endpoint_key(state), &identity[3..35]);
        assert_eq!(state_endpoint_key(state).len(), 32);
        assert_ne!(
            state_scope_identity(state),
            state_scope_identity(Path::new("/state/two"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn raw_unix_state_path_identities_and_endpoint_keys_are_lossless() {
        use std::os::unix::ffi::OsStrExt as _;

        // Two invalid UTF-8 byte sequences decode to the same replacement
        // character under lossy display. Identity must not: distinct raw
        // bytes have to keep distinct scopes and endpoints.
        let first = Path::new(std::ffi::OsStr::from_bytes(b"/s/\xff"));
        let second = Path::new(std::ffi::OsStr::from_bytes(b"/s/\xfe"));
        assert_eq!(first.to_string_lossy(), second.to_string_lossy());

        let first_scope = state_scope_identity(first);
        let second_scope = state_scope_identity(second);
        let first_endpoint = state_endpoint_key(first);
        let second_endpoint = state_endpoint_key(second);
        assert_eq!(state_scope_identity(first), first_scope);
        assert_eq!(state_endpoint_key(first), first_endpoint);
        assert_ne!(first_scope, second_scope);
        assert_ne!(first_endpoint, second_endpoint);
        // Endpoint and registry scope come from one digest, never a display
        // string: the key is the `v1-` scope's hex prefix.
        assert_eq!(first_endpoint, &first_scope[3..35]);
        assert_eq!(second_endpoint, &second_scope[3..35]);
    }

    #[cfg(windows)]
    #[test]
    fn windows_state_path_identity_preserves_case_prefix_and_utf16() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt as _;

        // Windows folds case and verbatim prefixes at the filesystem layer; the
        // registry identity deliberately keeps them distinct instead of
        // normalizing to a display string. The pipe name does fold them, so two
        // spellings of one state dir can still share a pipe (a known gap).
        let upper = Path::new(r"C:\State\thegn");
        let lower = Path::new(r"c:\state\thegn");
        let plain = Path::new(r"C:\State\thegn");
        let verbatim = Path::new(r"\\?\C:\State\thegn");

        assert_ne!(state_scope_identity(upper), state_scope_identity(lower));
        assert_ne!(state_endpoint_key(upper), state_endpoint_key(lower));
        assert_ne!(state_scope_identity(plain), state_scope_identity(verbatim));
        assert_ne!(state_endpoint_key(plain), state_endpoint_key(verbatim));

        // Windows paths are UTF-16. Distinct unpaired surrogates both become
        // U+FFFD under lossy display, but remain distinct in the path identity.
        let mut first_units: Vec<u16> = "C:\\State\\".encode_utf16().collect();
        first_units.push(0xD800);
        let mut second_units: Vec<u16> = "C:\\State\\".encode_utf16().collect();
        second_units.push(0xD801);
        let first_os = OsString::from_wide(&first_units);
        let second_os = OsString::from_wide(&second_units);
        let first = Path::new(&first_os);
        let second = Path::new(&second_os);

        assert_eq!(first.to_string_lossy(), second.to_string_lossy());
        assert_ne!(state_scope_identity(first), state_scope_identity(second));
        assert_ne!(state_endpoint_key(first), state_endpoint_key(second));
    }

    #[test]
    fn socket_path_limit_is_per_platform_and_boundary_exact() {
        assert_eq!(max_socket_path_len(true), 107, "Linux sun_path[108]");
        assert_eq!(
            max_socket_path_len(false),
            103,
            "macOS/BSD/illumos sun_path[104] — the cautious default"
        );

        // Exactly at the cap binds; one over does not. These boundaries are the
        // whole contract, and they were verified against a real macOS bind:
        // 103 succeeds, 104 fails with "AF_UNIX path too long".
        for linux in [true, false] {
            let max = max_socket_path_len(linux);
            let at = PathBuf::from("/".repeat(max));
            let over = PathBuf::from("/".repeat(max + 1));
            assert_eq!(check_socket_path_len(&at, max, false), Ok(()), "{linux}");
            assert_eq!(
                check_socket_path_len(&over, max, false),
                Err(SocketPathTooLong { len: max + 1, max }),
                "linux={linux}"
            );
        }

        // Windows is exempt — its pipe name is a fixed-length hash of this path.
        let huge = PathBuf::from("x".repeat(4096));
        assert_eq!(check_socket_path_len(&huge, 103, true), Ok(()));
    }

    #[test]
    fn resolved_socket_paths_are_measured_end_to_end() {
        // The realistic failure: a named profile reroots XDG_STATE_HOME under
        // ~/.thegn/profiles/<name>/state, so the path grows with both HOME and
        // the profile name. This one is 105 bytes — over the macOS cap — and
        // nothing about it is exotic.
        let d = DaemonConfig::default();
        let state = PathBuf::from(
            "/Users/blakea/.claude-profiles/regclaude/.thegn/profiles/client-acme-frontend/state/thegn",
        );
        let sock = d.socket_path(None, &state);
        let max = max_socket_path_len(false); // macOS
        assert_eq!(
            check_socket_path_len(&sock, max, false),
            Err(SocketPathTooLong { len: 105, max: 103 }),
            "path was {}",
            sock.display()
        );

        // The default (no profile) has comfortable headroom on the same HOME.
        let plain = d.socket_path(None, Path::new("/Users/blakea/.local/state/thegn"));
        assert_eq!(check_socket_path_len(&plain, max, false), Ok(()));
    }

    #[test]
    fn over_long_paths_fall_back_to_a_short_dir_and_keep_their_isolation() {
        let max = max_socket_path_len(false); // macOS
        // A real macOS per-user runtime dir: OS-created, 0700, 49 bytes.
        let short_dir = Path::new("/var/folders/3s/6g8mrdks3v36x90jfq4s8c0h0000gp/T");
        let d = DaemonConfig::default();

        // Fits ⇒ nothing moves. This is the case for almost everyone, and it
        // is what keeps existing daemons reachable.
        let plain = d.socket_path(None, Path::new("/Users/blakea/.local/state/thegn"));
        assert_eq!(
            resolve_socket_path(plain.clone(), Some(short_dir), max, false),
            plain
        );

        // Over the limit ⇒ relocated, and the result actually fits.
        let long_state = Path::new(
            "/Users/blakea/.claude-profiles/regclaude/.thegn/profiles/client-acme-frontend/state/thegn",
        );
        let long = d.socket_path(None, long_state);
        let moved = resolve_socket_path(long.clone(), Some(short_dir), max, false);
        assert_ne!(moved, long, "an unbindable path must be replaced");
        assert!(moved.starts_with(short_dir));
        assert_eq!(check_socket_path_len(&moved, max, false), Ok(()));

        // Isolation survives relocation: a different state dir ⇒ a different
        // socket, or two profiles would silently share one daemon.
        let other_state = Path::new(
            "/Users/blakea/.claude-profiles/regclaude/.thegn/profiles/client-acme-frontends/state/thegn",
        );
        let other = resolve_socket_path(
            d.socket_path(None, other_state),
            Some(short_dir),
            max,
            false,
        );
        assert_ne!(moved, other, "distinct state dirs must not collide");

        // No usable short dir ⇒ unchanged, and the caller degrades as before.
        assert_eq!(resolve_socket_path(long.clone(), None, max, false), long);

        // A short dir that is itself too deep is refused rather than trusted.
        let deep = PathBuf::from(format!("/{}", "d".repeat(120)));
        assert_eq!(
            resolve_socket_path(long.clone(), Some(&deep), max, false),
            long
        );
    }

    #[test]
    fn serve_defaults() {
        let s = ServeConfig::default();
        assert_eq!(s.bind, "127.0.0.1:5380");
        assert_eq!(s.topology, ServeTopology::Direct);
        assert!(!s.unsafe_allow_plaintext_non_loopback);
        let policy = s.resolve_transport(None, false).unwrap();
        assert_eq!(policy.exposure, ServeExposure::SafeLoopback);
        assert_eq!(policy.http_scheme(), "http");
        assert!(!s.require_approval);
        assert!(s.local_admin);
    }

    #[test]
    fn device_token_days_default_30_and_90() {
        let serve = ServeConfig::default();
        assert_eq!(serve.device_token_idle_days, 30);
        assert_eq!(serve.device_token_max_days, 90);
        assert!(serve.device_token_errors().is_empty());
    }

    #[test]
    fn device_token_idle_cannot_exceed_max() {
        let mut serve = ServeConfig {
            device_token_idle_days: 91,
            ..ServeConfig::default()
        };
        assert!(serve.device_token_errors()[0].contains("device_token_idle_days"));
        serve.device_token_idle_days = 0;
        assert!(serve.device_token_errors()[0].contains("device_token_idle_days"));
        serve.device_token_idle_days = 30;
        serve.device_token_max_days = 0;
        assert!(
            serve
                .device_token_errors()
                .iter()
                .any(|error| error.contains("max_days"))
        );
        serve.device_token_max_days = 366;
        assert!(
            serve
                .device_token_errors()
                .iter()
                .any(|error| error.contains("max_days"))
        );
        serve.device_token_idle_days = 365;
        serve.device_token_max_days = 365;
        assert!(serve.device_token_errors().is_empty());
    }

    #[test]
    fn non_loopback_plaintext_requires_the_named_unsafe_opt_in() {
        let serve = ServeConfig {
            bind: "0.0.0.0:5380".into(),
            advertise_host: "control.example.test".into(),
            ..ServeConfig::default()
        };
        let error = serve.resolve_transport(None, false).unwrap_err();
        assert!(error.contains("plaintext non-loopback"));
        assert!(error.contains("unsafe_allow_plaintext_non_loopback"));

        let policy = serve.resolve_transport(None, true).unwrap();
        assert_eq!(policy.exposure, ServeExposure::UnsafePlaintext);
        assert_eq!(policy.http_scheme(), "http");
        assert_eq!(policy.websocket_scheme(), "ws");
    }

    #[test]
    fn health_bind_is_disabled_by_default_and_parses_a_numeric_probe_address() {
        let serve = ServeConfig::default();
        assert!(serve.health_bind.is_empty());
        assert_eq!(serve.health_bind_addr().unwrap(), None);

        for (raw, expected) in [
            ("127.0.0.1:8080", "127.0.0.1:8080"),
            ("[::]:8080", "[::]:8080"),
            ("0.0.0.0:0", "0.0.0.0:0"),
            ("  [::1]:9123  ", "[::1]:9123"),
        ] {
            let serve = ServeConfig {
                health_bind: raw.into(),
                ..ServeConfig::default()
            };
            assert_eq!(
                serve.health_bind_addr().unwrap(),
                Some(expected.parse().unwrap()),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn health_bind_rejects_a_hostname_or_missing_port() {
        for raw in ["localhost:8080", "127.0.0.1", "0.0.0.0:http", "::1:8080"] {
            let serve = ServeConfig {
                health_bind: raw.into(),
                ..ServeConfig::default()
            };
            let error = serve.health_bind_addr().unwrap_err();
            assert!(error.contains("serve.health_bind"), "{raw:?}: {error}");
            assert!(error.contains("numeric IP:port"), "{raw:?}: {error}");
        }
    }

    #[test]
    fn bind_override_alone_cannot_widen_plaintext_exposure() {
        let mut serve = ServeConfig::default();
        assert!(
            serve
                .resolve_transport(Some("0.0.0.0:5380"), false)
                .is_err()
        );
        serve.advertise_host = "control.example.test".into();
        assert_eq!(
            serve
                .resolve_transport(Some("0.0.0.0:5380"), true)
                .unwrap()
                .exposure,
            ServeExposure::UnsafePlaintext
        );
    }

    #[test]
    fn safe_direct_cannot_advertise_an_unverified_remote_endpoint() {
        let mut serve = ServeConfig {
            advertise_host: "public.example.test".into(),
            ..ServeConfig::default()
        };
        let error = serve.resolve_transport(None, false).unwrap_err();
        assert!(error.contains("may advertise only a loopback IP or localhost"));

        for local in ["localhost", "thegn.localhost", "127.0.0.2", "[::1]"] {
            serve.advertise_host = local.into();
            assert_eq!(
                serve.resolve_transport(None, false).unwrap().exposure,
                ServeExposure::SafeLoopback
            );
        }

        serve.topology = ServeTopology::TlsTerminated;
        serve.advertise_host = "public.example.test".into();
        assert_eq!(
            serve.resolve_transport(None, false).unwrap().exposure,
            ServeExposure::TlsTerminated
        );
    }

    #[test]
    fn safe_direct_accepts_root_dot_localhost_names() {
        let mut serve = ServeConfig::default();
        for local in ["localhost.", "LocalHost.", "thegn.localhost."] {
            serve.advertise_host = local.into();
            let policy = serve
                .resolve_transport(None, false)
                .unwrap_or_else(|error| panic!("{local}: {error}"));
            assert_eq!(policy.exposure, ServeExposure::SafeLoopback, "{local}");
        }
        // The root dot does not turn a remote name into a loopback one.
        for remote in ["public.example.test.", "localhost.example.test."] {
            serve.advertise_host = remote.into();
            assert!(serve.resolve_transport(None, false).is_err(), "{remote}");
        }
    }

    #[test]
    fn tls_termination_requires_loopback_boundary_and_advertises_secure_schemes() {
        let mut serve = ServeConfig {
            topology: ServeTopology::TlsTerminated,
            advertise_host: "control.example.test".into(),
            ..ServeConfig::default()
        };
        let policy = serve.resolve_transport(None, false).unwrap();
        assert_eq!(policy.exposure, ServeExposure::TlsTerminated);
        assert_eq!(policy.http_scheme(), "https");
        assert_eq!(policy.websocket_scheme(), "wss");
        assert_eq!(
            policy.advertised_origin(policy.bind.port()),
            "https://control.example.test:443"
        );

        serve.bind = "10.0.0.2:5380".into();
        assert!(serve.resolve_transport(None, false).is_err());
    }

    #[test]
    fn declared_secure_topology_must_be_complete_and_non_contradictory() {
        let mut serve = ServeConfig {
            topology: ServeTopology::Tunnel,
            ..ServeConfig::default()
        };
        assert!(
            serve
                .resolve_transport(None, false)
                .unwrap_err()
                .contains("advertise_host")
        );
        serve.advertise_host = "127.0.0.1".into();
        assert_eq!(
            serve.resolve_transport(None, false).unwrap().exposure,
            ServeExposure::Tunnel
        );
        serve.unsafe_allow_plaintext_non_loopback = true;
        assert!(serve.resolve_transport(None, false).is_err());
    }

    #[test]
    fn advertised_host_is_host_only_and_ipv6_safe() {
        let mut serve = ServeConfig {
            topology: ServeTopology::TlsTerminated,
            advertise_host: "control.example.test:8443".into(),
            ..ServeConfig::default()
        };
        assert!(
            serve
                .resolve_transport(None, false)
                .unwrap_err()
                .contains("must not include a port")
        );

        serve.advertise_host = "2001:db8::1".into();
        serve.advertise_port = 8443;
        assert_eq!(
            serve
                .resolve_transport(None, false)
                .unwrap()
                .advertised_origin(5380),
            "https://[2001:db8::1]:8443"
        );

        for injected in [
            "evil&secure=1",
            "evil=1",
            "evil%26secure%3D1",
            "[::1",
            "-bad.example",
        ] {
            serve.advertise_host = injected.into();
            assert!(serve.resolve_transport(None, false).is_err(), "{injected}");
        }
    }

    fn iroh(relay: ServeRelayMode, urls: &[&str]) -> ServeIrohDiagnostics {
        ServeIrohConfig {
            relay,
            relay_urls: urls.iter().map(|u| (*u).to_string()).collect(),
            ..ServeIrohConfig::default()
        }
        .diagnostics()
    }

    #[test]
    fn serve_iroh_listen_defaults_off_and_parses() {
        let serve = ServeConfig::default();
        assert_eq!(serve.iroh.listen, ServeIrohListen::Off);
        assert_eq!(serve.iroh.relay, ServeRelayMode::Off);
        assert!(serve.iroh.relay_urls.is_empty());
        assert_eq!(serve.iroh.diagnostics(), ServeIrohDiagnostics::default());
        let parsed: ServeConfig = toml::from_str("").unwrap();
        assert_eq!(parsed.iroh.relay, ServeRelayMode::Off);
        let parsed: ServeConfig = toml::from_str("[iroh]\nrelay = \"n0\"\n").unwrap();
        assert_eq!(parsed.iroh.relay, ServeRelayMode::N0);
        let parsed: ServeConfig = toml::from_str("[iroh]\nlisten = \"relay\"\n").unwrap();
        assert_eq!(parsed.iroh.listen, ServeIrohListen::Relay);
        let parsed: ServeConfig = toml::from_str("[iroh]\nlisten = \"direct\"\n").unwrap();
        assert_eq!(parsed.iroh.listen, ServeIrohListen::Direct);
        // Loading is lenient (warn + default, like every `config_enum!`);
        // `config validate` rejects the spelling strictly.
        let parsed: ServeConfig = toml::from_str("[iroh]\nrelay = \"bogus\"\n").unwrap();
        assert_eq!(parsed.iroh.relay, ServeRelayMode::Off);
    }

    #[test]
    fn serve_iroh_custom_requires_https_url() {
        let empty = iroh(ServeRelayMode::Custom, &[]);
        assert_eq!(empty.errors.len(), 1, "{empty:?}");
        assert!(empty.errors[0].contains("at least one https:// URL"));

        let http = iroh(ServeRelayMode::Custom, &["http://relay.example"]);
        assert_eq!(http.errors.len(), 1, "{http:?}");
        assert!(http.errors[0].starts_with("serve.iroh.relay_urls[0] "));
        assert!(http.errors[0].ends_with("must use https"), "{http:?}");

        let ok = iroh(
            ServeRelayMode::Custom,
            &["https://relay.example", "https://relay2.example:8443/"],
        );
        assert_eq!(ok, ServeIrohDiagnostics::default());

        for (bad, reason) in [
            ("https://", "is not a valid URL"),
            ("not a url", "is not a valid URL"),
            ("", "must not be empty or padded"),
            (" https://relay.example", "must not be empty or padded"),
            ("file:///relay", "must use https"),
        ] {
            let d = iroh(ServeRelayMode::Custom, &[bad]);
            assert_eq!(d.errors.len(), 1, "{bad:?}: {d:?}");
            assert!(d.errors[0].ends_with(reason), "{bad:?}: {d:?}");
        }
    }

    #[test]
    fn serve_iroh_custom_rejects_path_query_and_userinfo() {
        let d = iroh(
            ServeRelayMode::Custom,
            &[
                "https://ok.example",
                "https://r.example/relay",
                "https://r.example/?x=1",
                "https://u:p@r.example",
                "https://u@r.example",
                "https://r.example/#f",
            ],
        );
        assert!(d.warnings.is_empty());
        let expected = [
            "serve.iroh.relay_urls[1] must not have a path",
            "serve.iroh.relay_urls[2] must not have a query",
            "serve.iroh.relay_urls[3] must not carry credentials",
            "serve.iroh.relay_urls[4] must not carry credentials",
            "serve.iroh.relay_urls[5] must not have a fragment",
        ];
        assert_eq!(d.errors, expected);
    }

    #[test]
    fn serve_iroh_custom_rejects_noncanonical_url_shapes() {
        for raw in [
            "https:relay.example",
            "https://relay.example/.",
            "https://@relay.example",
        ] {
            let diagnostics = iroh(ServeRelayMode::Custom, &[raw]);
            assert_eq!(diagnostics.errors.len(), 1, "{raw:?}: {diagnostics:?}");
            assert!(
                diagnostics.errors[0].starts_with("serve.iroh.relay_urls[0] "),
                "{raw:?}: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn serve_iroh_custom_rejects_embedded_whitespace_and_control_characters() {
        // `url::Url::parse` strips tabs and line breaks from anywhere in the
        // input, so these would otherwise validate as `relay.example`.
        for raw in [
            "https://relay.ex\tample",
            "https://relay.ex\nample",
            "https://relay.ex\rample",
            "ht\ttps://relay.example",
            "https://relay.example\u{0}",
            "https://relay .example",
        ] {
            let diagnostics = iroh(ServeRelayMode::Custom, &[raw]);
            assert_eq!(
                diagnostics.errors,
                ["serve.iroh.relay_urls[0] is not a valid URL"],
                "{raw:?}"
            );
        }
    }

    #[test]
    fn serve_iroh_n0_rejects_explicit_urls() {
        assert_eq!(
            iroh(ServeRelayMode::N0, &[]),
            ServeIrohDiagnostics::default()
        );
        let d = iroh(ServeRelayMode::N0, &["https://r.example"]);
        assert!(d.warnings.is_empty());
        assert_eq!(d.errors.len(), 1, "{d:?}");
        assert!(d.errors[0].contains("must be empty when relay = \"n0\""));
    }

    #[test]
    fn serve_iroh_off_warns_on_urls() {
        assert_eq!(
            iroh(ServeRelayMode::Off, &[]),
            ServeIrohDiagnostics::default()
        );
        // URLs are not validated while off: an http entry only warns.
        let d = iroh(ServeRelayMode::Off, &["http://bad"]);
        assert!(d.errors.is_empty(), "{d:?}");
        assert_eq!(d.warnings.len(), 1, "{d:?}");
        assert!(d.warnings[0].contains("ignored while relay = \"off\""));
    }
}
