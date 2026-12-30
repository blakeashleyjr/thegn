//! `thegn pair …` — pairing-credential management for thin clients.

use anyhow::{Context, Result};
#[cfg(feature = "iroh")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "iroh")]
use std::io::Read as _;
#[cfg(feature = "iroh")]
use std::str::FromStr as _;
use thegn_core::config::Config;
use thegn_core::control::{PairingUrl, ScopeSet, TokenKind};
#[cfg(feature = "iroh")]
use thegn_core::control_invite::{Invitation, MAX_INVITATION_BYTES};
use thegn_core::db::Db;
use thegn_core::outln;
use thegn_core::store::{ControlStore, PairingRow};
use thegn_svc::control::auth;
#[cfg(feature = "iroh")]
use thegn_svc::control::direct_peer::{ProfileRelay, invitation_target};

#[derive(clap::Subcommand, Clone)]
pub enum PairAction {
    /// Mint a single-use pairing code and print its pairing URL. The code is
    /// shown ONCE (only its hash is stored).
    New {
        /// Scopes the redeemed token will hold (csv of
        /// read,write,git,merge_add,exec,admin). Default: read.
        #[arg(long)]
        scope: Option<String>,
        /// Named scope bundle: `tui` = read,write,git,exec plus every
        /// user-level topic (never admin), for `thegn --connect`.
        #[arg(long, value_parser = ["tui"])]
        preset: Option<String>,
        /// Human label shown in `pair list` and approval prompts.
        #[arg(long, default_value = "")]
        label: String,
        /// Code lifetime in minutes.
        #[arg(long, default_value_t = 15)]
        ttl_mins: i64,
        /// Allow a user-level view topic (repeatable; e.g. weather, usage or notifications).
        #[arg(long = "allow-topic")]
        allow_topics: Vec<String>,
        /// Host to embed in the printed pairing URL (defaults to
        /// `[serve] advertise_host` or the concrete bind IP). Safe direct mode
        /// accepts only a loopback IP or localhost name.
        #[arg(long)]
        host: Option<String>,
        /// Port to embed in the printed pairing URL (the resolved public port
        /// by default: 443 for TLS termination, otherwise the backend port).
        #[arg(long)]
        port: Option<u16>,
    },
    /// Mint a phone invitation scoped to selected worktrees and workspaces, as
    /// a terminal QR code or a file. The phone redeems it over Iroh.
    #[cfg(feature = "iroh")]
    Phone {
        /// Worktree paths this phone may access (repeatable).
        #[arg(long = "worktree", required_unless_present = "workspace")]
        worktree: Vec<String>,
        /// Workspace (repo root) paths whose registered worktrees are visible
        /// now and later (repeatable).
        #[arg(long = "workspace")]
        workspace: Vec<String>,
        /// Also allow listing and answering approvals in these worktrees.
        #[arg(long)]
        approvals: bool,
        /// Also allow listing these worktrees' notifications and marking them read.
        #[arg(long)]
        inbox: bool,
        /// Human label shown in `pair list` and approval prompts.
        #[arg(long, default_value = "")]
        label: String,
        /// Code lifetime in minutes.
        #[arg(long, default_value_t = 15)]
        ttl_mins: i64,
        /// Iroh control peer ID of the server (default: the running `thegn serve`).
        #[arg(long)]
        endpoint_id: Option<String>,
        /// Concrete IP socket address the phone may dial (repeatable). Any
        /// `--address` or `--relay-url` replaces the running server's paths.
        #[arg(long = "address")]
        addresses: Vec<String>,
        /// Relay server URL the phone may dial through (https; repeatable).
        #[arg(long = "relay-url")]
        relay_urls: Vec<String>,
        /// Write the invitation to this new owner-only file instead of
        /// printing a QR code.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Print the QR code even when `--out` is given (it holds the one-time
        /// code: do not screenshot or share it).
        #[arg(long)]
        qr: bool,
    },
    /// List pairings (codes and tokens) with their state.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Revoke a pairing by id — its live streams close within five seconds.
    Revoke { id: String },
    /// Approve a parked token (the `[serve] require_approval` flow).
    Approve { id: String },
    /// Iroh control pairing over direct or relay paths and the reconnectable scoped profile.
    #[cfg(feature = "iroh")]
    Direct {
        #[command(subcommand)]
        action: DirectAction,
    },
}

#[cfg(feature = "iroh")]
#[derive(clap::Subcommand, Clone)]
pub enum DirectAction {
    /// Mint a scoped one-time code and save a protected direct invitation
    /// file, show it as a terminal QR code, or both.
    New {
        /// The stable direct control peer ID printed by `thegn serve`.
        #[arg(long)]
        endpoint_id: String,
        /// Concrete IP socket address printed by `thegn serve` (repeatable).
        #[arg(long = "address")]
        addresses: Vec<String>,
        /// Relay server URL the invited peer may dial through (https; repeatable).
        #[arg(long = "relay-url")]
        relay_urls: Vec<String>,
        /// Scopes inherited by the redeemed control token.
        #[arg(long, default_value = "read")]
        scope: String,
        /// Human label shown in `pair list` and approval prompts.
        #[arg(long, default_value = "")]
        label: String,
        /// Code lifetime in minutes.
        #[arg(long, default_value_t = 15)]
        ttl_mins: i64,
        /// New owner-only invitation file; must not already exist. Optional
        /// with `--qr`.
        #[arg(long, required_unless_present = "qr")]
        out: Option<std::path::PathBuf>,
        /// Print the invitation as a terminal QR code (it holds the one-time
        /// code: do not screenshot or share it).
        #[arg(long)]
        qr: bool,
    },
    /// Redeem an invitation from a file or stdin and save a reconnectable profile.
    Redeem {
        /// Local name for the authenticated peer profile.
        name: String,
        /// JSON or QR-text invitation file; stdin is read when omitted.
        #[arg(long)]
        invitation_file: Option<std::path::PathBuf>,
    },
    /// Make an authenticated read-scoped control request to the saved peer.
    Me {
        name: String,
        /// Print one JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[cfg(feature = "iroh")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectProfile {
    endpoint: iroh::EndpointAddr,
    token_ref: String,
    pairing_id: String,
    scopes: String,
    /// The relay policy `me` dials under. Absent in profiles saved before it
    /// existed, which fall back to `relay_urls`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay: Option<ProfileRelay>,
    /// Legacy relay URL list; read for older profiles, never written.
    #[serde(default, skip_serializing)]
    relay_urls: Vec<String>,
}

#[cfg(feature = "iroh")]
impl DirectProfile {
    /// The saved relay policy, validated. Older profiles derive it from their
    /// relay URL list (none means direct-only).
    fn relay(&self) -> Result<ProfileRelay> {
        match &self.relay {
            Some(relay) => {
                anyhow::ensure!(
                    self.relay_urls.is_empty(),
                    "saved direct peer profile has both `relay` and legacy `relay_urls`"
                );
                relay.policy()?;
                Ok(relay.clone())
            }
            None => ProfileRelay::from_urls(&self.relay_urls),
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

fn pairing_url(host: &str, port: u16, code: String, secure: bool) -> PairingUrl {
    PairingUrl {
        host: host.to_owned(),
        port,
        code,
        secure,
        fp: None,
    }
}

fn print_pairing_link(url: &PairingUrl) {
    outln!("url        : {}", url.encode());
    outln!("web        : {}", url.web_form());
    outln!("(single-use; only its hash is stored — this is the last time it is shown)");
}

/// Redact secret-shaped values and credential tokens, then neutralize terminal
/// controls and bidi/invisible format characters in text from a peer or the
/// state DB.
fn safe_terminal_text(text: &str) -> String {
    let redacted = thegn_core::log_redact::redact_text_line(text);
    let credentials = thegn_core::lead_confine::redact_credentials(&redacted);
    thegn_core::terminal_text::display_text(&credentials).into_owned()
}

/// Replace credential-shaped strings anywhere in a peer JSON reply before
/// emission. Legitimate metadata is unchanged; a token echoed into a value or
/// key is replaced with the fixed marker instead of reaching stdout.
#[cfg(feature = "iroh")]
fn redact_json_credentials(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::String(text) => {
            Value::String(thegn_core::lead_confine::redact_credentials(&text).into_owned())
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(redact_json_credentials).collect())
        }
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| {
                    (
                        thegn_core::lead_confine::redact_credentials(&key).into_owned(),
                        redact_json_credentials(value),
                    )
                })
                .collect(),
        ),
        other => other,
    }
}

/// One JSON document for terminal display with control and format characters
/// escaped inside strings, keeping the parsed value unchanged.
fn terminal_safe_json_pretty<T: serde::Serialize + ?Sized>(value: &T) -> Result<String> {
    let json = serde_json::to_string_pretty(value)?;
    Ok(thegn_core::pipeline_report::json_terminal_safe(&json).into_owned())
}

/// Route a pairing state change through the running service, so its
/// `Approved` / `Revoked` frame reaches the streams that watch the pairing
/// (a revoke drops a live stream on the next event). `Ok(true)`: the service did
/// it. `Ok(false)`: no service is reachable, and the caller writes the database
/// directly, as pairing management always could. `Err`: the service refused.
fn route_through_service(cfg: &Config, id: &str, approve: bool) -> Result<bool> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        // Pairings live in this machine's daemon: stay local even when
        // `THEGN_CONNECT` is exported.
        let Ok(handle) = crate::control_handle::open_for_cli_local(cfg).await else {
            return Ok(false);
        };
        let done = if approve {
            handle.pairing_approve(id).await
        } else {
            handle.pairing_revoke(id).await
        };
        match done {
            Ok(()) => Ok(true),
            // The service answered: its refusal is the answer.
            Err(error @ crate::control_handle::HandleError::Api { .. }) => Err(error.into()),
            // It did not answer: fall back to the database.
            Err(crate::control_handle::HandleError::Transport(_)) => Ok(false),
        }
    })
}

pub fn run(cfg: &Config, action: PairAction) -> Result<()> {
    #[cfg(feature = "iroh")]
    let action = match action {
        PairAction::Direct { action } => return run_direct(action),
        action => action,
    };
    let db = Db::open()?;
    match action {
        PairAction::New {
            scope,
            preset,
            label,
            ttl_mins,
            allow_topics,
            host,
            port,
        } => {
            // Treat URL overrides as inputs to the same validated policy as
            // startup. In particular, `--host` must not bypass host-only URL
            // validation and accidentally place a path/query beside a secret.
            let mut effective_serve = cfg.serve.clone();
            if let Some(host) = host {
                effective_serve.advertise_host = host;
            }
            if let Some(port) = port {
                effective_serve.advertise_port = port;
            }
            let transport = effective_serve
                .resolve_transport(None, false)
                .map_err(anyhow::Error::msg)?;
            let (scope, allow_topics) = resolve_grant(preset.as_deref(), scope, allow_topics)?;
            let scopes = ScopeSet::parse(&scope);
            if scopes.is_empty() {
                anyhow::bail!(
                    "no valid scopes in {scope:?} (use csv of read,write,git,merge_add,exec,admin)"
                );
            }
            for topic in &allow_topics {
                if !is_user_view_topic_allowed(topic) {
                    anyhow::bail!(
                        "unknown user-level view topic {topic:?} (allowed: config, weather, usage, notifications, shares, plugins, lead, calendar:<yyyy-mm>)"
                    );
                }
            }
            let now = now_ms();
            let delay_ms = u64::try_from(ttl_mins.max(1))
                .ok()
                .and_then(|minutes| minutes.checked_mul(60_000));
            let expires = delay_ms
                .and_then(|delay| thegn_core::time_policy::deadline_millis(now, delay))
                .context("pairing lifetime exceeds the supported duration or epoch range")?;
            let mut minted = auth::mint(
                TokenKind::PairingCode,
                scopes,
                &label,
                None,
                Some(expires),
                now,
            );
            minted.row.allow_topics = allow_topics;
            db.put_pairing(&minted.row)?;
            let url = pairing_url(
                &transport.advertise_host,
                transport.advertise_port(transport.bind.port()),
                minted.token,
                transport.http_scheme() == "https",
            );
            outln!("pairing id : {}", minted.row.pairing_id);
            outln!("scopes     : {}", minted.row.scope);
            outln!(
                "allow topics: {}",
                if minted.row.allow_topics.is_empty() {
                    "(none)".into()
                } else {
                    minted.row.allow_topics.join(", ")
                }
            );
            if scopes.allows(thegn_core::control::Scope::Read) {
                outln!("note       : {}", thegn_svc::control::READ_SCOPE_NOTICE);
            }
            outln!("expires    : in {} min", ttl_mins.max(1));
            print_pairing_link(&url);
        }
        #[cfg(feature = "iroh")]
        PairAction::Phone {
            worktree,
            workspace,
            approvals,
            inbox,
            label,
            ttl_mins,
            endpoint_id,
            addresses,
            relay_urls,
            out,
            qr,
        } => {
            if worktree
                .iter()
                .chain(&workspace)
                .any(|path| path.trim().is_empty())
            {
                anyhow::bail!("--worktree and --workspace values must not be empty");
            }
            let now = now_ms();
            let endpoint = phone_endpoint(endpoint_id, addresses, relay_urls, || {
                crate::daemon::iroh_advert::serving(&db, &crate::daemon::scope_key(), now)
            })?;
            let scopes = ScopeSet::parse("read,write");
            let delay_ms = u64::try_from(ttl_mins.max(1))
                .ok()
                .and_then(|minutes| minutes.checked_mul(60_000));
            let expires = delay_ms
                .and_then(|delay| thegn_core::time_policy::deadline_millis(now, delay))
                .context("pairing lifetime exceeds the supported duration or epoch range")?;
            let mut minted = auth::mint(
                TokenKind::PairingCode,
                scopes,
                &label,
                None,
                Some(expires),
                now,
            );
            minted.row.device_kind = Some("phone".into());
            let policy = thegn_core::device_policy::DevicePolicy::phone_default(worktree)
                .with_workspaces(workspace);
            let policy = if approvals {
                policy.with_approvals()
            } else {
                policy
            };
            let policy = if inbox { policy.with_inbox() } else { policy };
            minted.row.device_policy = Some(policy.to_json()?);
            // Never an HTTP link: a phone code redeems only over Iroh.
            let prepared =
                PreparedInvitation::new(endpoint, minted.token, label, qr || out.is_none())?;
            prepared.store(&db, &minted.row, out.as_deref())?;
            outln!("pairing id : {}", minted.row.pairing_id);
            outln!("scopes     : {}", minted.row.scope);
            outln!("worktrees  : {}", policy.worktrees.join(", "));
            outln!("workspaces : {}", policy.workspaces.join(", "));
            outln!("approvals  : {}", approvals);
            outln!("inbox      : {}", inbox);
            outln!("expires    : in {} min", ttl_mins.max(1));
            outln!("peer       : {}", prepared.peer);
            outln!(
                "paths      : {} direct, {} relay",
                prepared.addresses,
                prepared.relays
            );
            if let Some(out) = &out {
                let line = format!("invitation : {}", out.display());
                outln!("{}", safe_terminal_text(&line));
            }
            outln!(
                "(single-use; once the phone redeems it, find its token with `thegn pair list` and run `thegn pair approve <id>`)"
            );
            if let Some(block) = &prepared.qr {
                print_qr(block);
            }
        }
        PairAction::List { json } => {
            let rows = db.pairings()?;
            if json {
                let out: Vec<_> = rows.iter().map(pairing_json).collect();
                outln!("{}", terminal_safe_json_pretty(&out)?);
            } else if rows.is_empty() {
                outln!("no pairings");
            } else {
                let now = now_ms();
                for p in rows {
                    outln!("{}", pairing_list_line(&p, now));
                }
            }
        }
        PairAction::Revoke { id } => {
            // Look up first so a nonexistent / already-revoked id fails loudly
            // instead of claiming success: the exit code is what scripts/CI
            // branch on, and the DB UPDATE is a no-op (0 rows) in those cases.
            let row = db
                .pairings()?
                .into_iter()
                .find(|p| p.pairing_id == id)
                .ok_or_else(|| anyhow::anyhow!("no pairing with id {id}"))?;
            if row.revoked_at.is_some() {
                anyhow::bail!("pairing {id} is already revoked");
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            if let Some(client) = runtime.block_on(
                crate::daemon::client::connect_daemon_for_pairing_revoke(&cfg.daemon),
            )? {
                let path = format!("/_local/pairings/{id}");
                runtime.block_on(client.call_raw("DELETE", &path, None))?;
            } else {
                db.revoke_pairing(&id, now_ms())?;
            }
            outln!("{}", safe_terminal_text(&format!("revoked {id}")));
        }
        PairAction::Approve { id } => {
            // Same reasoning as Revoke: don't report success for a missing id
            // or one already approved/revoked (the UPDATE matches 0 rows) —
            // the non-zero exit is what scripting/CI relies on.
            let row = db
                .pairings()?
                .into_iter()
                .find(|p| p.pairing_id == id)
                .ok_or_else(|| anyhow::anyhow!("no pairing with id {id}"))?;
            if row.revoked_at.is_some() {
                anyhow::bail!("pairing {id} is revoked; cannot approve");
            }
            if row.approved_at.is_some() {
                anyhow::bail!("pairing {id} is already approved");
            }
            if !route_through_service(cfg, &id, true)? {
                anyhow::ensure!(
                    db.approve_pairing(&id, now_ms())?,
                    "pairing {id} is expired or cannot be approved"
                );
            }
            outln!("{}", safe_terminal_text(&format!("approved {id}")));
        }
        #[cfg(feature = "iroh")]
        PairAction::Direct { .. } => unreachable!("direct pairing returned above"),
    }
    Ok(())
}

pub(crate) fn is_valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(feature = "iroh")]
fn profile_name(name: &str) -> Result<&str> {
    anyhow::ensure!(
        is_valid_profile_name(name),
        "profile name must be 1–64 ASCII letters, digits, '-' or '_'"
    );
    Ok(name)
}

/// The profile's persistent Iroh client key, created on first use. The
/// daemon sees the same endpoint ID from every `thegn` process that uses the
/// profile, so it can recognise the client across restarts.
#[cfg(feature = "iroh")]
fn client_identity(profile: &str) -> Result<[u8; 32]> {
    client_identity_with(
        profile,
        crate::secret::resolve_stored_identity,
        |account, value| {
            let secret_ref = crate::secret::store(account, value)
                .context("persist Iroh client identity in keyring or owner-only secret file")?;
            crate::secret::resolve(&secret_ref).context("verify persisted Iroh client identity")
        },
    )
}

/// [`client_identity`] over an injected secret store. `save` returns the
/// value as the store reads it back.
#[cfg(feature = "iroh")]
fn client_identity_with(
    profile: &str,
    load: impl FnOnce(&str) -> Result<Option<String>>,
    save: impl FnOnce(&str, &str) -> Result<String>,
) -> Result<[u8; 32]> {
    fn decode(value: &str) -> Option<[u8; 32]> {
        let value = value.trim().as_bytes();
        if value.len() != 64 || !value.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            let pair = std::str::from_utf8(&value[index * 2..index * 2 + 2]).ok()?;
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(bytes)
    }

    let account = format!("iroh-client-{profile}");
    if let Some(existing) = load(&account)? {
        // Never replace a stored key that cannot be read: the daemon may
        // have bound this profile's pairing to it.
        return decode(&existing)
            .with_context(|| format!("stored Iroh client identity {account} is malformed"));
    }
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).context("generate Iroh client identity")?;
    let encoded: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    decode(&save(&account, &encoded)?)
        .with_context(|| format!("persisted Iroh client identity {account} did not round-trip"))
}

#[cfg(feature = "iroh")]
fn profile_dir() -> Result<thegn_core::fsperm::PrivateDir> {
    let path = thegn_core::util::xdg_state_home().join("thegn/direct-peers");
    thegn_core::fsperm::ensure_private_dir(&path)
        .context("prepare private direct-peer profile directory")?;
    thegn_core::fsperm::open_private_dir(&path)
        .context("open private direct-peer profile directory")
}

#[cfg(feature = "iroh")]
fn read_invitation(file: Option<std::path::PathBuf>) -> Result<Invitation> {
    match file {
        Some(path) => {
            let text =
                thegn_core::fsperm::read_owner_only_secret_file(&path, MAX_INVITATION_BYTES as u64)
                    .map_err(|error| anyhow::anyhow!("invitation file refused: {error:?}"))?;
            parse_invitation(text.as_bytes())
        }
        None => read_invitation_from(std::io::stdin()),
    }
}

#[cfg(feature = "iroh")]
fn read_invitation_from(reader: impl std::io::Read) -> Result<Invitation> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_INVITATION_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    parse_invitation(&bytes)
}

#[cfg(feature = "iroh")]
fn parse_invitation(bytes: &[u8]) -> Result<Invitation> {
    Invitation::parse(bytes).map_err(anyhow::Error::msg)
}

#[cfg(feature = "iroh")]
fn relay_policy(urls: &[String]) -> Result<thegn_svc::control::iroh::RelayPolicy> {
    use thegn_svc::control::iroh::RelayPolicy;

    if urls.is_empty() {
        return Ok(RelayPolicy::Disabled);
    }
    let urls = urls
        .iter()
        .enumerate()
        .map(|(index, url)| {
            anyhow::ensure!(
                thegn_core::control_invite::is_valid_relay_url(url),
                "invalid relay URL at index {index}: expected HTTPS without credentials, query, or fragment"
            );
            iroh::RelayUrl::from_str(url)
                .with_context(|| format!("invalid relay URL at index {index}"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(RelayPolicy::Custom(urls))
}

#[cfg(feature = "iroh")]
fn invitation_endpoint(
    invite: &Invitation,
) -> Result<(iroh::EndpointAddr, thegn_svc::control::iroh::RelayPolicy)> {
    let id = iroh::EndpointId::from_str(&invite.endpoint_id)
        .context("invalid invitation endpoint ID")?;
    let policy = relay_policy(&invite.relay_urls)?;
    let mut addrs = Vec::with_capacity(invite.addresses.len() + invite.relay_urls.len());
    for address in &invite.addresses {
        let socket = std::net::SocketAddr::from_str(address)
            .with_context(|| format!("invalid direct socket address {address:?}"))?;
        anyhow::ensure!(
            !socket.ip().is_unspecified() && socket.port() != 0,
            "invitation address must have a concrete IP and port"
        );
        addrs.push(iroh::TransportAddr::Ip(socket));
    }
    for (index, url) in invite.relay_urls.iter().enumerate() {
        addrs.push(iroh::TransportAddr::Relay(
            iroh::RelayUrl::from_str(url)
                .with_context(|| format!("invalid relay URL at index {index}"))?,
        ));
    }
    Ok((iroh::EndpointAddr::from_parts(id, addrs), policy))
}

/// Printed with every `--qr` code: a phone that scans it gets none of the
/// `device_kind = "phone"` restrictions that `redeem` applies.
#[cfg(feature = "iroh")]
const QR_UNRESTRICTED_WARNING: &str = "warning: this is an ordinary control token, \
not a restricted phone token — no worktree fence, endpoint binding or idle expiry; \
it keeps its scopes until `thegn pair revoke`";

/// Print the one-line warnings, then the QR block. On a terminal each line is
/// drawn white on black so lit glyphs read as light modules on any theme.
#[cfg(feature = "iroh")]
fn print_qr(block: &str) {
    use std::io::IsTerminal as _;
    let tty = std::io::stdout().is_terminal();
    outln!("{QR_UNRESTRICTED_WARNING}");
    outln!("warning: this QR holds a one-time pairing code — do not screenshot or share it");
    for line in block.lines() {
        if tty {
            outln!("\x1b[97;40m{line}\x1b[0m");
        } else {
            outln!("{line}");
        }
    }
}

/// Create the missing parent of an invitation `--out` path owner-only (0700).
/// An existing directory keeps its mode: it may be the user's working directory.
#[cfg(feature = "iroh")]
fn ensure_invitation_parent(out: &std::path::Path) -> Result<()> {
    let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    if parent.exists() {
        return Ok(());
    }
    thegn_core::fsperm::ensure_private_dir(parent).with_context(|| {
        format!(
            "create owner-only invitation directory {}",
            parent.display()
        )
    })
}

/// Where an invited peer dials: the server's Iroh peer ID and its paths.
#[cfg(feature = "iroh")]
#[derive(Debug, PartialEq, Eq)]
struct InviteEndpoint {
    endpoint_id: String,
    addresses: Vec<String>,
    relay_urls: Vec<String>,
}

/// Fill in what the operator left out from the running `thegn serve`. Paths
/// given explicitly replace the server's own.
#[cfg(feature = "iroh")]
fn phone_endpoint(
    endpoint_id: Option<String>,
    addresses: Vec<String>,
    relay_urls: Vec<String>,
    serving: impl FnOnce() -> Result<Option<crate::daemon::iroh_advert::ServingIroh>>,
) -> Result<InviteEndpoint> {
    let has_path = !addresses.is_empty() || !relay_urls.is_empty();
    let endpoint_id = match endpoint_id {
        Some(endpoint_id) if has_path => {
            return Ok(InviteEndpoint {
                endpoint_id,
                addresses,
                relay_urls,
            });
        }
        other => other,
    };
    let serving = serving()?.context(
        "no running `thegn serve` with an Iroh listener; start `thegn serve --iroh-direct`, or give --endpoint-id with --address or --relay-url",
    )?;
    if let Some(given) = endpoint_id {
        anyhow::ensure!(
            given == serving.endpoint_id,
            "--endpoint-id is not the running server's peer ID; also give --address or --relay-url"
        );
    }
    let (addresses, relay_urls) = if has_path {
        (addresses, relay_urls)
    } else {
        (serving.addresses, serving.relay_urls)
    };
    Ok(InviteEndpoint {
        endpoint_id: serving.endpoint_id,
        addresses,
        relay_urls,
    })
}

/// A validated, encoded invitation whose code is not stored yet. Building it
/// first means a bad endpoint or a too-narrow terminal leaves no live code.
#[cfg(feature = "iroh")]
struct PreparedInvitation {
    peer: iroh::EndpointId,
    addresses: usize,
    relays: usize,
    encoded: String,
    qr: Option<String>,
}

#[cfg(feature = "iroh")]
impl PreparedInvitation {
    fn new(endpoint: InviteEndpoint, code: String, label: String, qr: bool) -> Result<Self> {
        let InviteEndpoint {
            endpoint_id,
            addresses,
            relay_urls,
        } = endpoint;
        let peer = iroh::EndpointId::from_str(&endpoint_id)
            .context("invalid direct control endpoint ID")?;
        anyhow::ensure!(
            !addresses.is_empty() || !relay_urls.is_empty(),
            "give at least one --address or --relay-url"
        );
        ProfileRelay::from_urls(&relay_urls).context("validate --relay-url")?;
        let (address_count, relays) = (addresses.len(), relay_urls.len());
        let invitation = Invitation::new(peer.to_string(), addresses, relay_urls, code, label)
            .map_err(anyhow::Error::msg)?;
        let encoded = invitation.encode().map_err(anyhow::Error::msg)?;
        let qr = if qr {
            Some(crate::qr::render_for_width(
                &invitation.qr_text().map_err(anyhow::Error::msg)?,
                crate::qr::terminal_columns(),
            )?)
        } else {
            None
        };
        Ok(Self {
            peer,
            addresses: address_count,
            relays,
            encoded,
            qr,
        })
    }

    /// Store the code's row, then write the invitation to `out` if given.
    fn store(&self, db: &Db, row: &PairingRow, out: Option<&std::path::Path>) -> Result<()> {
        // Before the row is stored, so a failure leaves no undelivered code.
        if let Some(out) = out {
            ensure_invitation_parent(out)?;
        }
        db.put_pairing(row)?;
        if let Some(out) = out {
            thegn_core::fsperm::write_owner_only_new(out, self.encoded.as_bytes())
                .with_context(|| format!("create owner-only invitation {}", out.display()))?;
        }
        Ok(())
    }
}

#[cfg(feature = "iroh")]
fn run_direct(action: DirectAction) -> Result<()> {
    use thegn_svc::control::client::{ControlAddr, ControlClient};

    match action {
        DirectAction::New {
            endpoint_id,
            addresses,
            relay_urls,
            scope,
            label,
            ttl_mins,
            out,
            qr,
        } => {
            let scopes = ScopeSet::parse(&scope);
            anyhow::ensure!(!scopes.is_empty(), "no valid scopes in {scope:?}");
            let now = now_ms();
            let delay_ms = u64::try_from(ttl_mins.max(1))
                .ok()
                .and_then(|minutes| minutes.checked_mul(60_000));
            let expires = delay_ms
                .and_then(|delay| thegn_core::time_policy::deadline_millis(now, delay))
                .context("pairing lifetime exceeds the supported duration or epoch range")?;
            let minted = auth::mint(
                TokenKind::PairingCode,
                scopes,
                &label,
                None,
                Some(expires),
                now,
            );
            let endpoint = InviteEndpoint {
                endpoint_id,
                addresses,
                relay_urls,
            };
            let prepared = PreparedInvitation::new(endpoint, minted.token, label, qr)?;
            prepared.store(&Db::open()?, &minted.row, out.as_deref())?;
            let line = format!(
                "created direct invitation {} · peer {} · scopes [{}] · expires in {} min{}",
                out.as_ref()
                    .map_or_else(|| "(QR only)".to_owned(), |out| out.display().to_string()),
                prepared.peer,
                minted.row.scope,
                ttl_mins.max(1),
                if prepared.relays == 0 {
                    String::new()
                } else {
                    format!(" · relays {}", prepared.relays)
                }
            );
            outln!("{}", safe_terminal_text(&line));
            if let Some(block) = &prepared.qr {
                print_qr(block);
            }
        }
        DirectAction::Redeem {
            name,
            invitation_file,
        } => {
            let name = profile_name(&name)?;
            let invite = read_invitation(invitation_file)?;
            let pair = |addr: ControlAddr| -> Result<serde_json::Value> {
                let client = ControlClient::new(addr).with_iroh_secret(&client_identity(name)?);
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    let result = client.pair(&invite.code, &invite.label).await;
                    client.close_iroh_session().await;
                    result
                })
            };
            let profile = redeem_profile(name, &invite, pair, crate::secret::store, profile_dir)?;
            let line = direct_redeem_line(name, &profile.endpoint.id.to_string(), &profile.scopes);
            let line = format!("{line} · {}", relay_label(profile.relay()?.urls().len()));
            outln!("{}", line);
        }
        DirectAction::Me { name, json } => {
            let (profile, addr) = load_peer(&name)?;
            let client = ControlClient::new(addr).with_iroh_secret(&client_identity(&name)?);
            let reply = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let reply = client.me_with_path().await;
                    client.close_iroh_session().await;
                    reply
                })?;
            if json {
                let value = redact_json_credentials(me_json(reply.me, reply.path.as_ref())?);
                super::emit_json(&value)?;
                return Ok(());
            }
            let line = direct_peer_line(
                &profile.endpoint.id.to_string(),
                &profile.pairing_id,
                &profile.scopes,
            );
            outln!("{}", line);
            outln!("{}", safe_terminal_text(&path_line(reply.path.as_ref())));
            outln!("{}", safe_terminal_text(&serde_json::to_string(&reply.me)?));
        }
    }
    Ok(())
}

/// Redeem `invite` and save the profile `name`. The dial, the secret store and
/// the profile directory are injected so a test can run without a peer or a
/// keyring.
#[cfg(feature = "iroh")]
fn redeem_profile(
    name: &str,
    invite: &Invitation,
    pair: impl FnOnce(thegn_svc::control::client::ControlAddr) -> Result<serde_json::Value>,
    store: impl FnOnce(&str, &str) -> Result<String>,
    dir: impl FnOnce() -> Result<thegn_core::fsperm::PrivateDir>,
) -> Result<DirectProfile> {
    let (endpoint, relay) = invitation_target(invite)?;
    let result = pair(thegn_svc::control::client::ControlAddr::Iroh {
        endpoint: endpoint.clone(),
        relay: relay.policy()?,
        token: String::new(),
    })?;
    let token = result
        .get("token")
        .and_then(serde_json::Value::as_str)
        .context("pair response omitted token")?;
    let pairing_id = result
        .get("pairing_id")
        .and_then(serde_json::Value::as_str)
        .context("pair response omitted pairing id")?;
    let scopes = result
        .get("scopes")
        .and_then(serde_json::Value::as_str)
        .context("pair response omitted scopes")?;
    validate_pair_token(token, pairing_id)?;
    validate_pair_scopes(scopes)?;
    let secret_name = format!("thegn-iroh-{pairing_id}");
    let token_ref = store(&secret_name, token)
        .context("store direct peer token in the OS keyring or owner-only secret file")?;
    let profile = DirectProfile {
        endpoint,
        token_ref,
        pairing_id: pairing_id.to_owned(),
        scopes: scopes.to_owned(),
        relay: Some(relay),
        relay_urls: Vec::new(),
    };
    dir()?.write_owner_only_atomic(&format!("{name}.json"), &serde_json::to_vec(&profile)?)?;
    Ok(profile)
}

/// The control address of the saved direct peer `name`: its Iroh endpoint,
/// relay policy and resolved token. Shared by `thegn pair direct me` and
/// `thegn --connect peer:NAME`. Blocking (profile read, keyring lookup).
///
/// The token reference must be keyring- or file-backed: an `env:` reference
/// (or anything else `secret::resolve` would accept) is refused, so a saved
/// profile can never be redirected to whatever an environment variable holds.
#[cfg(feature = "iroh")]
pub(crate) fn peer_control_addr(name: &str) -> Result<thegn_svc::control::client::ControlAddr> {
    load_peer(name).map(|(_, addr)| addr)
}

#[cfg(feature = "iroh")]
fn load_peer(name: &str) -> Result<(DirectProfile, thegn_svc::control::client::ControlAddr)> {
    let name = profile_name(name)?;
    let dir = profile_dir()?;
    let bytes = dir
        .read_regular(&format!("{name}.json"), 16 * 1024)?
        .with_context(|| format!("no direct peer profile named {name}"))?;
    let profile: DirectProfile =
        serde_json::from_slice(&bytes).context("parse saved direct peer profile")?;
    ensure_stored_token_ref(&profile.token_ref)?;
    let token = crate::secret::resolve(&profile.token_ref).context("resolve direct peer token")?;
    let addr = thegn_svc::control::client::ControlAddr::Iroh {
        endpoint: profile.endpoint.clone(),
        relay: profile.relay()?.policy()?,
        token,
    };
    Ok((profile, addr))
}

/// A saved peer's token must live in the keyring or a protected file.
#[cfg(feature = "iroh")]
fn ensure_stored_token_ref(token_ref: &str) -> Result<()> {
    anyhow::ensure!(
        !token_ref.starts_with("env:"),
        "saved direct peer token reference is an env: reference, which is refused; it must use the keyring or protected file store"
    );
    anyhow::ensure!(
        token_ref.starts_with("keyring:") || token_ref.starts_with("file:"),
        "saved direct peer token reference must use the keyring or protected file store"
    );
    Ok(())
}

#[cfg(feature = "iroh")]
fn relay_label(relays: usize) -> String {
    match relays {
        0 => "direct only".to_owned(),
        1 => "1 relay".to_owned(),
        n => format!("{n} relays"),
    }
}

#[cfg(feature = "iroh")]
fn validate_pair_token(token: &str, pairing_id: &str) -> Result<()> {
    let (kind, parts) =
        thegn_core::control::parse_token(token).context("pair response token is malformed")?;
    anyhow::ensure!(
        kind == TokenKind::Control,
        "pair response token must be a control token"
    );
    anyhow::ensure!(
        parts.id == pairing_id,
        "pair response pairing id does not match its token"
    );
    Ok(())
}

#[cfg(feature = "iroh")]
fn validate_pair_scopes(scopes: &str) -> Result<()> {
    let parsed = ScopeSet::parse(scopes);
    anyhow::ensure!(
        !parsed.is_empty() && parsed.to_csv() == scopes,
        "pair response scopes are not a canonical control scope list"
    );
    Ok(())
}

#[cfg(feature = "iroh")]
fn direct_redeem_line(name: &str, peer: &str, scopes: &str) -> String {
    safe_terminal_text(&format!("paired {name} · peer {peer} · scopes [{scopes}]"))
}

#[cfg(feature = "iroh")]
fn direct_peer_line(peer: &str, pairing_id: &str, scopes: &str) -> String {
    safe_terminal_text(&format!(
        "peer {peer} · pairing {pairing_id} · scopes [{scopes}]"
    ))
}

#[cfg(feature = "iroh")]
fn path_line(path: Option<&thegn_svc::control::client::ControlPath>) -> String {
    match path {
        Some(path) => format!("path: {path}"),
        None => "path: unknown".to_owned(),
    }
}

#[cfg(feature = "iroh")]
fn me_json(
    mut me: serde_json::Value,
    path: Option<&thegn_svc::control::client::ControlPath>,
) -> Result<serde_json::Value> {
    let object = me
        .as_object_mut()
        .context("/v1/me response must be a JSON object")?;
    object.insert("path".to_owned(), serde_json::to_value(path)?);
    Ok(me)
}

/// One human-readable `thegn pair list` row, with terminal controls and
/// bidi/invisible format characters from labels or remote metadata neutralized.
fn pairing_list_line(p: &PairingRow, now: i64) -> String {
    let state = if p.revoked_at.is_some() {
        "revoked"
    } else if p.kind == "code" && p.redeemed_at.is_some() {
        "redeemed"
    } else if p.expires_at.is_some_and(|e| e <= now) {
        "expired"
    } else if p.kind == "token" && p.approved_at.is_none() {
        "pending approval"
    } else {
        "live"
    };
    safe_terminal_text(&format!(
        "{}  {:5}  {:5}  [{}]  topics=[{}]  {}  {}",
        p.pairing_id,
        p.kind,
        device_cell(p),
        p.scope,
        p.allow_topics.join(","),
        state,
        p.label
    ))
}

/// The `device` cell of `thegn pair list`: the device kind, or `-` for an
/// ordinary token.
fn device_cell(p: &PairingRow) -> &str {
    p.device_kind.as_deref().unwrap_or("-")
}

/// One `thegn pair list --json` object. The device policy is emitted as parsed
/// JSON; a stored policy that does not parse is kept as a string so `--json`
/// never fails on a bad row.
fn pairing_json(p: &PairingRow) -> serde_json::Value {
    let device_policy = match p.device_policy.as_deref() {
        None => serde_json::Value::Null,
        Some(raw) => serde_json::from_str::<serde_json::Value>(raw)
            .unwrap_or_else(|_| serde_json::Value::String(raw.to_string())),
    };
    serde_json::json!({
        "pairing_id": p.pairing_id,
        "kind": p.kind,
        "scopes": p.scope,
        "allow_topics": p.allow_topics,
        "label": p.label,
        "parent_id": p.parent_id,
        "created_at": p.created_at,
        "expires_at": p.expires_at,
        "redeemed_at": p.redeemed_at,
        "approved_at": p.approved_at,
        "revoked_at": p.revoked_at,
        "device_kind": p.device_kind,
        "device_policy": device_policy,
        "bound_peer": p.bound_peer,
    })
}

#[cfg(all(test, feature = "iroh"))]
mod direct_tests {
    use super::*;
    use thegn_svc::control::client::ControlPath;

    const INVITATION: &str = r#"{"endpoint_id":"peer-id","addresses":["192.0.2.7:4567"],"code":"tgc1_single-use-code","label":"laptop"}"#;

    /// THE-3720: the client key is created once per profile, stored under
    /// `iroh-client-<profile>`, and read back unchanged by a later process.
    #[test]
    fn client_identity_is_created_once_and_persists_per_profile() {
        use std::cell::RefCell;
        use std::collections::HashMap;

        let store = RefCell::new(HashMap::<String, String>::new());
        let identity = |profile: &str| {
            client_identity_with(
                profile,
                |account| Ok(store.borrow().get(account).cloned()),
                |account, value| {
                    store.borrow_mut().insert(account.into(), value.into());
                    Ok(value.to_owned())
                },
            )
            .unwrap()
        };

        let first = identity("laptop");
        assert_eq!(
            store.borrow().keys().collect::<Vec<_>>(),
            ["iroh-client-laptop"]
        );
        assert_eq!(identity("laptop"), first, "a restart must reuse the key");
        assert_ne!(identity("phone"), first, "each profile has its own key");
        assert_eq!(store.borrow().len(), 2);
    }

    /// An unreadable stored key is an error, never a silently replaced
    /// identity.
    #[test]
    fn malformed_client_identity_is_refused_not_replaced() {
        let error = client_identity_with(
            "laptop",
            |_| Ok(Some("not-a-key".into())),
            |_, _| panic!("a malformed stored key must not be overwritten"),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("iroh-client-laptop is malformed"),
            "{error:#}"
        );
    }

    #[test]
    fn inaccessible_client_identity_is_not_replaced_and_recovers() {
        use std::cell::Cell;

        let writes = Cell::new(0);
        let original = [7u8; 32];
        let encoded: String = original.iter().map(|byte| format!("{byte:02x}")).collect();
        let failed = client_identity_with(
            "laptop",
            |_| anyhow::bail!("temporary secret backend failure"),
            |_, _| {
                writes.set(writes.get() + 1);
                Ok(String::new())
            },
        );
        assert!(failed.is_err());
        let recovered = client_identity_with(
            "laptop",
            |_| Ok(Some(encoded)),
            |_, _| {
                writes.set(writes.get() + 1);
                Ok(String::new())
            },
        )
        .unwrap();
        assert_eq!(writes.get(), 0);
        assert_eq!(
            iroh::SecretKey::from_bytes(&recovered).public(),
            iroh::SecretKey::from_bytes(&original).public()
        );
    }

    #[test]
    fn direct_pair_reply_token_and_id_are_validated() {
        let secret = "a".repeat(thegn_core::control::TOKEN_SECRET_HEX);
        let token = format!("tgc1_01234567_{secret}");
        validate_pair_token(&token, "01234567").unwrap();
        assert!(validate_pair_token(&token, "76543210").is_err());
        assert!(validate_pair_token(&token, "bad\u{1b}[2Jid").is_err());
        assert!(validate_pair_token("not-a-token", "01234567").is_err());
        let code = format!("tgp1_01234567_{secret}");
        assert!(validate_pair_token(&code, "01234567").is_err());
    }

    #[test]
    fn direct_pair_reply_scopes_use_the_protocol_vocabulary() {
        validate_pair_scopes("read").unwrap();
        validate_pair_scopes("read,git").unwrap();
        validate_pair_scopes("read,write,git,merge_add,exec,admin").unwrap();
        let secret = "a".repeat(thegn_core::control::TOKEN_SECRET_HEX);
        let token = format!("tgc1_01234567_{secret}");
        assert!(validate_pair_scopes(&token).is_err());
        assert!(validate_pair_scopes("read,unknown").is_err());
        assert!(validate_pair_scopes("read,git").is_ok());
        assert!(validate_pair_scopes("git,read").is_err());
        assert!(validate_pair_scopes("").is_err());
    }

    #[test]
    fn direct_pair_summaries_neutralize_remote_text() {
        let hostile = "scope\u{1b}[31m\u{202e} --token supersecret";
        let secret = "a".repeat(thegn_core::control::TOKEN_SECRET_HEX);
        let token = format!("tgc1_01234567_{secret}");
        let echoed = format!("label {token} --token supersecret");
        let sensitive = |line: &str| {
            line.chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive)
        };
        for line in [
            direct_redeem_line("home", "peer-id", hostile),
            direct_peer_line("peer-id", hostile, hostile),
            direct_peer_line("peer-id", "01234567", &echoed),
        ] {
            assert!(!sensitive(&line), "{line:?}");
            assert!(line.contains(thegn_core::log_redact::REDACTED), "{line:?}");
            assert!(!line.contains("supersecret"), "{line:?}");
            assert!(!line.contains(&token), "{line:?}");
        }
        let token_line = direct_redeem_line("home", "peer-id", &token);
        assert!(!token_line.contains(&token), "{token_line:?}");
        assert!(
            token_line.contains(thegn_core::lead_confine::REDACTED_CREDENTIAL),
            "{token_line:?}"
        );
    }

    #[test]
    fn direct_me_json_redacts_credential_tokens_but_keeps_metadata() {
        let secret = "a".repeat(thegn_core::control::TOKEN_SECRET_HEX);
        let token = format!("tgc1_01234567_{secret}");
        let value = serde_json::json!({
            "pairing_id": "01234567",
            "label": format!("phone {token}"),
            "scopes": "read"
        });
        let redacted = redact_json_credentials(value);
        assert_eq!(redacted["pairing_id"], "01234567");
        assert_eq!(redacted["scopes"], "read");
        assert!(!redacted["label"].as_str().unwrap().contains(&token));
        assert!(
            redacted["label"]
                .as_str()
                .unwrap()
                .contains(thegn_core::lead_confine::REDACTED_CREDENTIAL)
        );

        let me_line = safe_terminal_text(
            &serde_json::to_string(&serde_json::json!({"label": format!("phone {token}")}))
                .unwrap(),
        );
        assert!(!me_line.contains(&token), "{me_line:?}");
    }

    #[test]
    fn a_saved_peer_token_must_be_keyring_or_file_backed_never_env() {
        assert!(ensure_stored_token_ref("keyring:thegn-iroh-p1").is_ok());
        assert!(ensure_stored_token_ref("file:/run/secret").is_ok());
        let refused = ensure_stored_token_ref("env:THEGN_PEER_TOKEN").unwrap_err();
        assert!(refused.to_string().contains("env:"), "{refused}");
        assert!(ensure_stored_token_ref("literal-token").is_err());
    }

    #[test]
    fn direct_me_path_line_names_direct_relay_and_unknown() {
        assert_eq!(
            path_line(Some(&ControlPath::Direct("1.2.3.4:5".parse().unwrap()))),
            "path: direct 1.2.3.4:5"
        );
        assert_eq!(
            path_line(Some(&ControlPath::Relay("https://r.example/".into()))),
            "path: relay https://r.example/"
        );
        assert_eq!(path_line(None), "path: unknown");
    }

    #[test]
    fn direct_me_json_adds_path_object() {
        let relay = ControlPath::Relay("https://r.example/".into());
        let value = me_json(serde_json::json!({"scopes":"read"}), Some(&relay)).unwrap();
        assert_eq!(value["path"]["kind"], "relay");
        assert_eq!(value["path"]["addr"], "https://r.example/");
        assert_eq!(value["scopes"], "read");

        let value = me_json(serde_json::json!({"scopes":"read"}), None).unwrap();
        assert!(value["path"].is_null());
        assert!(me_json(serde_json::json!([]), None).is_err());
    }

    #[test]
    fn direct_redeem_reads_json_from_stdin_without_putting_code_in_argv() {
        let invite = read_invitation_from(std::io::Cursor::new(INVITATION)).unwrap();
        assert_eq!(invite.endpoint_id, "peer-id");
        assert_eq!(invite.addresses, ["192.0.2.7:4567"]);
        assert_eq!(invite.code, "tgc1_single-use-code");
        assert_eq!(invite.label, "laptop");
    }

    #[test]
    fn direct_redeem_accepts_owner_only_file_and_refuses_world_readable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invite.json");
        thegn_core::fsperm::write_owner_only_new(&path, INVITATION.as_bytes()).unwrap();
        assert_eq!(
            read_invitation(Some(path.clone())).unwrap().code,
            "tgc1_single-use-code"
        );

        if crate::platform::make_world_readable_for_test(&path).unwrap() {
            let error = read_invitation(Some(path)).err().unwrap().to_string();
            assert!(error.contains("invitation file refused"));
            assert!(!error.contains("tgc1_single-use-code"));
        }
    }

    #[test]
    fn invitation_out_creates_an_owner_only_parent_and_file() {
        use thegn_core::fsperm::mode_bits;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("nested").join("dir");
        let out = dir.join("desktop.invite");
        ensure_invitation_parent(&out).unwrap();
        thegn_core::fsperm::write_owner_only_new(&out, INVITATION.as_bytes()).unwrap();
        assert!(dir.is_dir());
        // `None` on platforms without mode bits.
        if let Some(mode) = mode_bits(&dir).unwrap() {
            assert_eq!(mode, 0o700);
        }
        if let Some(mode) = mode_bits(&out).unwrap() {
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn invitation_out_leaves_an_existing_parent_alone() {
        use thegn_core::fsperm::mode_bits;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("shared");
        std::fs::create_dir(&dir).unwrap();
        let before = mode_bits(&dir).unwrap();
        ensure_invitation_parent(&dir.join("x.invite")).unwrap();
        assert_eq!(mode_bits(&dir).unwrap(), before);

        ensure_invitation_parent(std::path::Path::new("invite.json")).unwrap();
    }

    #[derive(clap::Parser)]
    struct DirectCli {
        #[command(subcommand)]
        action: DirectAction,
    }

    const NEW_ARGV: [&str; 6] = ["t", "new", "--endpoint-id", "p", "--address", "192.0.2.1:1"];

    fn typical_invitation() -> Invitation {
        Invitation::new(
            "0123456789abcdef".repeat(4),
            vec!["192.0.2.10:12345".into(), "[2001:db8::7]:4567".into()],
            vec!["https://relay.example.com/".into()],
            format!("tgp1_89abcdef_{}", "0123456789abcdef".repeat(4)),
            "my phone".into(),
        )
        .unwrap()
    }

    #[test]
    fn qr_flag_makes_out_optional() {
        use clap::Parser as _;
        let with_qr = DirectCli::try_parse_from(NEW_ARGV.iter().copied().chain(["--qr"])).unwrap();
        let DirectAction::New { out, qr, .. } = with_qr.action else {
            panic!("expected new");
        };
        assert_eq!(out, None);
        assert!(qr);

        let neither = DirectCli::try_parse_from(NEW_ARGV).err().unwrap();
        assert_eq!(
            neither.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );

        let with_out =
            DirectCli::try_parse_from(NEW_ARGV.iter().copied().chain(["--out", "x.json"])).unwrap();
        let DirectAction::New { out, qr, .. } = with_out.action else {
            panic!("expected new");
        };
        assert_eq!(out, Some(std::path::PathBuf::from("x.json")));
        assert!(!qr);

        let both =
            DirectCli::try_parse_from(NEW_ARGV.iter().copied().chain(["--out", "x.json", "--qr"]))
                .unwrap();
        let DirectAction::New { out, qr, .. } = both.action else {
            panic!("expected new");
        };
        assert_eq!(out, Some(std::path::PathBuf::from("x.json")));
        assert!(qr);

        let relay_only = DirectCli::try_parse_from([
            "t",
            "new",
            "--endpoint-id",
            "p",
            "--relay-url",
            "https://relay.example.com/",
            "--qr",
        ])
        .unwrap();
        let DirectAction::New {
            addresses,
            relay_urls,
            out,
            qr,
            ..
        } = relay_only.action
        else {
            panic!("expected new");
        };
        assert!(addresses.is_empty());
        assert_eq!(relay_urls, ["https://relay.example.com/"]);
        assert_eq!(out, None);
        assert!(qr);
    }

    #[test]
    fn typical_invitation_qr_fits_80_columns() {
        let invitation = typical_invitation();
        assert_eq!(invitation.code.len(), 78);
        let json = invitation.encode().unwrap();
        assert_eq!(json.len(), 293);
        let text = invitation.qr_text().unwrap();
        assert_eq!(text.len(), 306);
        assert!(
            text.len() <= 331,
            "version 13-M holds 334 data bytes, 331 in byte mode after mode overhead"
        );
        let block = crate::qr::render_for_width(&text, 80).unwrap();
        assert!(block.lines().all(|line| line.chars().count() == 77));
    }

    #[test]
    fn phone_endpoint_defaults_from_the_running_server() {
        let serving = || {
            Ok(Some(crate::daemon::iroh_advert::ServingIroh {
                daemon_id: "d1".into(),
                endpoint_id: "server".into(),
                addresses: vec!["192.0.2.7:4567".into()],
                relay_urls: vec!["https://relay.example.com/".into()],
            }))
        };
        let defaulted = phone_endpoint(None, Vec::new(), Vec::new(), serving).unwrap();
        assert_eq!(defaulted.endpoint_id, "server");
        assert_eq!(defaulted.addresses, ["192.0.2.7:4567"]);
        assert_eq!(defaulted.relay_urls, ["https://relay.example.com/"]);

        // An explicit path replaces every advertised one.
        let narrowed =
            phone_endpoint(None, vec!["192.0.2.9:1".into()], Vec::new(), serving).unwrap();
        assert_eq!(narrowed.endpoint_id, "server");
        assert_eq!(narrowed.addresses, ["192.0.2.9:1"]);
        assert!(narrowed.relay_urls.is_empty());

        // Another server's ID never gets this server's paths.
        assert!(phone_endpoint(Some("other".into()), Vec::new(), Vec::new(), serving).is_err());

        let explicit = phone_endpoint(
            Some("other".into()),
            vec!["192.0.2.9:1".into()],
            Vec::new(),
            || panic!("explicit details need no running server"),
        )
        .unwrap();
        assert_eq!(explicit.endpoint_id, "other");

        let error = phone_endpoint(None, Vec::new(), Vec::new(), || Ok(None)).unwrap_err();
        assert!(error.to_string().contains("--iroh-direct"), "{error}");
    }

    #[test]
    fn invitation_qr_text_round_trips_through_invitation_parse() {
        let invite = typical_invitation();
        let text = invite.qr_text().unwrap();
        let parsed = Invitation::parse(text.as_bytes()).unwrap();
        assert_eq!(parsed, invite);
        assert_eq!(parsed.relay_urls, ["https://relay.example.com/"]);
        assert_eq!(parsed.code, invite.code);
    }

    #[test]
    fn direct_redeem_bounds_and_rejects_unknown_invitation_fields() {
        let oversized = vec![b' '; 16 * 1024];
        assert!(parse_invitation(&oversized).is_err());
        assert!(
            parse_invitation(
                br#"{"endpoint_id":"peer","addresses":["192.0.2.7:4567"],"code":"x","unexpected":true}"#
            )
            .is_err()
        );
    }

    fn relay_endpoint() -> iroh::EndpointAddr {
        iroh::EndpointAddr::from_parts(
            iroh::SecretKey::from_bytes(&[7; 32]).public(),
            [iroh::TransportAddr::Relay(
                iroh::RelayUrl::from_str("https://relay.example.com/").unwrap(),
            )],
        )
    }

    #[test]
    fn direct_profile_without_relay_field_still_loads() {
        let endpoint = iroh::EndpointAddr::from_parts(
            iroh::SecretKey::from_bytes(&[7; 32]).public(),
            [iroh::TransportAddr::Ip("192.0.2.7:4567".parse().unwrap())],
        );
        let old_profile = serde_json::json!({
            "endpoint": serde_json::to_value(&endpoint).unwrap(),
            "token_ref": "keyring:x",
            "pairing_id": "p",
            "scopes": "read"
        });
        let profile: DirectProfile = serde_json::from_value(old_profile).unwrap();
        assert_eq!(profile.relay().unwrap(), ProfileRelay::Disabled);
        assert_eq!(
            profile.relay().unwrap().policy().unwrap(),
            thegn_svc::control::iroh::RelayPolicy::Disabled
        );
    }

    #[test]
    fn legacy_relay_url_profile_loads_as_custom_policy() {
        let legacy = serde_json::json!({
            "endpoint": serde_json::to_value(relay_endpoint()).unwrap(),
            "token_ref": "keyring:x",
            "pairing_id": "p",
            "scopes": "read",
            "relay_urls": ["https://relay.example.com/"]
        });
        let profile: DirectProfile = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            profile.relay().unwrap(),
            ProfileRelay::Custom {
                urls: vec!["https://relay.example.com/".into()]
            }
        );
        // Rewriting it stores the policy, not the legacy list.
        let rewritten = serde_json::to_value(DirectProfile {
            relay: Some(profile.relay().unwrap()),
            relay_urls: Vec::new(),
            ..profile
        })
        .unwrap();
        assert!(rewritten.get("relay_urls").is_none());
        assert_eq!(rewritten["relay"]["mode"], "custom");
    }

    #[test]
    fn relay_profile_stores_its_policy_and_round_trips() {
        let relay = ProfileRelay::Custom {
            urls: vec![
                "https://relay.example.com/".into(),
                "https://relay2.example.com/".into(),
            ],
        };
        let profile = DirectProfile {
            endpoint: relay_endpoint(),
            token_ref: "keyring:x".into(),
            pairing_id: "p".into(),
            scopes: "read".into(),
            relay: Some(relay.clone()),
            relay_urls: Vec::new(),
        };
        let value = serde_json::to_value(&profile).unwrap();
        assert_eq!(value["relay"]["mode"], "custom");
        assert!(value.get("relay_urls").is_none());
        let loaded: DirectProfile = serde_json::from_value(value).unwrap();
        assert_eq!(loaded.relay().unwrap(), relay);
        assert_eq!(
            loaded.relay().unwrap().policy().unwrap(),
            thegn_svc::control::iroh::RelayPolicy::Custom(vec![
                iroh::RelayUrl::from_str("https://relay.example.com/").unwrap(),
                iroh::RelayUrl::from_str("https://relay2.example.com/").unwrap(),
            ])
        );
    }

    #[test]
    fn saved_profile_with_credentialed_relay_is_refused_without_echoing_it() {
        let profile = DirectProfile {
            endpoint: relay_endpoint(),
            token_ref: "keyring:x".into(),
            pairing_id: "p".into(),
            scopes: "read".into(),
            relay: Some(ProfileRelay::Custom {
                urls: vec!["https://user:secret@relay.example.com/".into()],
            }),
            relay_urls: Vec::new(),
        };
        let error = format!("{:#}", profile.relay().unwrap_err());
        assert!(error.contains("index 0"), "{error}");
        assert!(!error.contains("secret"), "{error}");

        let mixed = serde_json::json!({
            "endpoint": serde_json::to_value(relay_endpoint()).unwrap(),
            "token_ref": "keyring:x",
            "pairing_id": "p",
            "scopes": "read",
            "relay": {"mode": "disabled"},
            "relay_urls": ["https://relay.example.com/"]
        });
        let profile: DirectProfile = serde_json::from_value(mixed).unwrap();
        assert!(profile.relay().is_err());
    }

    #[test]
    fn relay_url_errors_do_not_echo_credentials() {
        let error = ProfileRelay::from_urls(&["https://user:secret@relay.example.com/".into()])
            .unwrap_err()
            .to_string();
        assert!(error.contains("index 0"));
        assert!(!error.contains("secret"));
    }

    /// THE-4601: the redeem path dials a relay-only invitation under its
    /// relays and saves that policy, so `me` can dial the peer again.
    #[test]
    fn redeeming_a_relay_only_invitation_saves_its_relay_policy() {
        use thegn_svc::control::client::ControlAddr;
        use thegn_svc::control::iroh::RelayPolicy;

        let url = "https://relay.example.com/";
        let secret = "a".repeat(thegn_core::control::TOKEN_SECRET_HEX);
        let token = format!("tgc1_01234567_{secret}");
        let invite = Invitation::new(
            relay_endpoint().id.to_string(),
            Vec::new(),
            vec![url.into()],
            format!("tgp1_89abcdef_{secret}"),
            "laptop".into(),
        )
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("direct-peers");
        let open = || -> Result<thegn_core::fsperm::PrivateDir> {
            thegn_core::fsperm::ensure_private_dir(&path)?;
            Ok(thegn_core::fsperm::open_private_dir(&path)?)
        };

        redeem_profile(
            "home",
            &invite,
            |addr| {
                let ControlAddr::Iroh { relay, .. } = addr else {
                    panic!("redeem must dial over Iroh");
                };
                assert_eq!(
                    relay,
                    RelayPolicy::Custom(vec![iroh::RelayUrl::from_str(url).unwrap()])
                );
                Ok(serde_json::json!({
                    "token": token,
                    "pairing_id": "01234567",
                    "scopes": "read"
                }))
            },
            |_, _| Ok("keyring:thegn-iroh-01234567".into()),
            open,
        )
        .unwrap();

        let bytes = open()
            .unwrap()
            .read_regular("home.json", 16 * 1024)
            .unwrap()
            .unwrap();
        let saved: DirectProfile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            saved.relay,
            Some(ProfileRelay::Custom {
                urls: vec![url.into()]
            })
        );
    }

    #[test]
    fn redeem_summary_names_the_relay_policy() {
        assert_eq!(relay_label(0), "direct only");
        assert_eq!(relay_label(1), "1 relay");
        assert_eq!(relay_label(2), "2 relays");
    }

    #[test]
    fn invitation_file_and_stdin_enforce_the_exact_byte_limit() {
        let dir = tempfile::tempdir().unwrap();
        let exact_path = dir.path().join("exact.json");
        let base = INVITATION.as_bytes();
        let mut exact = base.to_vec();
        exact.resize(MAX_INVITATION_BYTES, b' ');
        assert_eq!(exact.len(), MAX_INVITATION_BYTES);
        thegn_core::fsperm::write_owner_only_new(&exact_path, &exact).unwrap();
        assert!(read_invitation(Some(exact_path)).is_ok());
        assert!(read_invitation_from(std::io::Cursor::new(exact)).is_ok());

        let oversized_path = dir.path().join("oversized.json");
        let mut oversized = base.to_vec();
        oversized.resize(MAX_INVITATION_BYTES + 1, b' ');
        thegn_core::fsperm::write_owner_only_new(&oversized_path, &oversized).unwrap();
        assert!(read_invitation(Some(oversized_path)).is_err());
        assert!(read_invitation_from(std::io::Cursor::new(oversized)).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct PairCli {
        #[command(subcommand)]
        action: PairAction,
    }

    #[cfg(feature = "iroh")]
    #[test]
    fn phone_workspace_flag_does_not_require_worktree() {
        let parsed = PairCli::try_parse_from(["thegn", "phone", "--workspace", "/r"]).unwrap();
        match parsed.action {
            PairAction::Phone {
                workspace,
                worktree,
                ..
            } => {
                assert_eq!(workspace, vec!["/r".to_owned()]);
                assert!(worktree.is_empty());
            }
            _ => panic!("expected phone action"),
        }
    }

    #[test]
    fn phone_requires_worktree_or_workspace() {
        assert!(PairCli::try_parse_from(["thegn", "phone"]).is_err());
    }

    #[test]
    fn phone_inbox_flag_is_off_by_default() {
        for (args, expected) in [
            (vec!["thegn", "phone", "--worktree", "/w"], false),
            (vec!["thegn", "phone", "--worktree", "/w", "--inbox"], true),
        ] {
            match PairCli::try_parse_from(args).unwrap().action {
                PairAction::Phone { inbox, .. } => assert_eq!(inbox, expected),
                _ => panic!("expected phone action"),
            }
        }
    }

    #[test]
    fn phone_approvals_flag_adds_answer_caps() {
        let policy =
            thegn_core::device_policy::DevicePolicy::phone_default(["/work"]).with_approvals();
        assert_eq!(policy.capabilities.len(), 8);
        assert!(policy.capabilities.contains("approvals.list"));
        assert!(policy.capabilities.contains("approvals.answer"));
        assert!(!policy.capabilities.contains("approvals.redeem"));
    }

    fn row() -> PairingRow {
        PairingRow {
            pairing_id: "p1".into(),
            kind: "token".into(),
            token_hash: "h".into(),
            scope: "read".into(),
            label: String::new(),
            parent_id: None,
            created_at: 1,
            expires_at: None,
            redeemed_at: None,
            approved_at: Some(1),
            revoked_at: None,
            device_kind: None,
            device_policy: None,
            bound_peer: None,
            allow_topics: Vec::new(),
        }
    }

    #[test]
    fn pair_list_json_includes_device_fields_and_parses_policy() {
        let plain = pairing_json(&row());
        assert_eq!(plain.get("device_kind"), Some(&serde_json::Value::Null));
        assert_eq!(plain.get("device_policy"), Some(&serde_json::Value::Null));
        assert_eq!(plain.get("bound_peer"), Some(&serde_json::Value::Null));

        let mut device = row();
        device.device_kind = Some("phone".into());
        device.device_policy = Some(r#"{"scopes":["read"]}"#.into());
        device.bound_peer = Some("peer-a".into());
        let json = pairing_json(&device);
        assert_eq!(json["device_kind"], "phone");
        assert_eq!(json["bound_peer"], "peer-a");
        assert!(json["device_policy"].is_object(), "{json}");
        assert_eq!(json["device_policy"]["scopes"][0], "read");
    }

    #[test]
    fn pair_list_json_keeps_unparseable_policy_as_string() {
        let mut device = row();
        device.device_policy = Some("not json{".into());
        assert_eq!(pairing_json(&device)["device_policy"], "not json{");
    }

    #[test]
    fn pair_list_device_cell_dashes_when_absent() {
        let mut p = row();
        assert_eq!(device_cell(&p), "-");
        p.device_kind = Some("phone".into());
        assert_eq!(device_cell(&p), "phone");
    }

    #[test]
    fn pair_list_text_and_json_neutralize_control_characters() {
        let mut p = row();
        p.label = "laptop\u{1b}[31m\u{202e} --token supersecret".into();
        p.device_kind = Some("phone\u{1b}[2J".into());
        let line = pairing_list_line(&p, 2);
        let sensitive = |text: &str| {
            text.chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive)
        };
        assert!(!sensitive(&line), "{line:?}");
        assert!(line.contains(thegn_core::log_redact::REDACTED), "{line:?}");
        assert!(!line.contains("supersecret"), "{line:?}");

        let value = serde_json::json!({"label": p.label.clone(), "scope": "read\u{202e}"});
        let json = terminal_safe_json_pretty(&value).unwrap();
        let json_sensitive = |text: &str| {
            text.chars()
                .any(|ch| ch != '\n' && thegn_core::terminal_text::is_terminal_sensitive(ch))
        };
        assert!(!json_sensitive(&json), "{json:?}");
        assert!(!json.contains('\u{202e}'), "{json:?}");
        assert!(json.contains("\\u202e"), "{json:?}");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, value);
    }
}

/// The fixed user-level topics. A calendar month is a separate grant each, so
/// it is not in this list (see [`is_user_view_topic_allowed`]).
const USER_VIEW_TOPICS: &[&str] = &[
    "config",
    "weather",
    "usage",
    "notifications",
    "shares",
    "plugins",
    "lead",
];

/// What `--preset tui` grants: enough to draw and drive a remote terminal UI.
const TUI_PRESET_SCOPES: &str = "read,write,git,exec";

/// The scopes and topics `pair new` mints from its flags. A preset owns the
/// scopes, so naming both is refused rather than merged; `--allow-topic` adds
/// to a preset's topics (a calendar month, for one).
fn resolve_grant(
    preset: Option<&str>,
    scope: Option<String>,
    allow_topics: Vec<String>,
) -> Result<(String, Vec<String>)> {
    let Some(preset) = preset else {
        return Ok((scope.unwrap_or_else(|| "read".into()), allow_topics));
    };
    if scope.is_some() {
        anyhow::bail!("--preset {preset} sets the scopes itself; drop --scope");
    }
    anyhow::ensure!(
        !ScopeSet::parse(TUI_PRESET_SCOPES).allows(thegn_core::control::Scope::Admin),
        "the {preset} preset must not grant admin"
    );
    let mut topics: Vec<String> = USER_VIEW_TOPICS.iter().map(|t| (*t).to_owned()).collect();
    for topic in allow_topics {
        if !topics.contains(&topic) {
            topics.push(topic);
        }
    }
    Ok((TUI_PRESET_SCOPES.to_owned(), topics))
}

/// The user-level topics a pairing can be granted: the fixed ones, and one
/// canonical `calendar:<yyyy-mm>` per month (a month is a separate grant).
fn is_user_view_topic_allowed(topic: &str) -> bool {
    USER_VIEW_TOPICS.contains(&topic)
        || matches!(
            thegn_core::view::TopicId::parse(topic),
            thegn_core::view::TopicId::Calendar { .. }
        )
}

#[cfg(test)]
mod view_topic_tests {
    use super::{USER_VIEW_TOPICS, is_user_view_topic_allowed, resolve_grant};
    use thegn_core::control::{Scope, ScopeSet};

    #[test]
    fn tui_preset_has_no_admin_and_all_user_topics() {
        let (scope, topics) = resolve_grant(
            Some("tui"),
            None,
            vec!["weather".into(), "calendar:2026-03".into()],
        )
        .unwrap();
        let scopes = ScopeSet::parse(&scope);
        for granted in [Scope::Read, Scope::Write, Scope::Git, Scope::Exec] {
            assert!(scopes.allows(granted), "{granted:?}");
        }
        assert!(!scopes.allows(Scope::Admin));
        let mut expected: Vec<&str> = USER_VIEW_TOPICS.to_vec();
        expected.push("calendar:2026-03");
        assert_eq!(topics, expected, "asked-for topics add, without duplicates");
        assert!(topics.iter().all(|t| is_user_view_topic_allowed(t)));
    }

    #[test]
    fn tui_preset_rejects_explicit_scope() {
        // Even the value the preset would pick, or the plain default: the
        // person asked for two different things.
        for scope in ["read", "admin", "read,write,git,exec"] {
            let error = resolve_grant(Some("tui"), Some(scope.into()), Vec::new()).unwrap_err();
            assert_eq!(
                error.to_string(),
                "--preset tui sets the scopes itself; drop --scope"
            );
        }
    }

    #[test]
    fn without_a_preset_the_scope_defaults_to_read() {
        assert_eq!(
            resolve_grant(None, None, Vec::new()).unwrap(),
            ("read".to_owned(), Vec::new())
        );
        assert_eq!(
            resolve_grant(None, Some("read,exec".into()), vec!["usage".into()]).unwrap(),
            ("read,exec".to_owned(), vec!["usage".to_owned()])
        );
    }

    #[test]
    fn pair_allowlist_accepts_the_user_level_topics() {
        assert!(is_user_view_topic_allowed("config"));
        assert!(is_user_view_topic_allowed("weather"));
        assert!(is_user_view_topic_allowed("usage"));
        assert!(is_user_view_topic_allowed("notifications"));
        assert!(is_user_view_topic_allowed("shares"));
        assert!(is_user_view_topic_allowed("plugins"));
        assert!(is_user_view_topic_allowed("lead"));
        assert!(is_user_view_topic_allowed("calendar:2026-03"));
        for bad in [
            "calendar:2026-3",
            "calendar:2026-13",
            "calendar:",
            "pipeline",
            "*",
        ] {
            assert!(!is_user_view_topic_allowed(bad), "{bad}");
        }
        assert!(!is_user_view_topic_allowed(
            "panel:wt_0123456789abcdef:review"
        ));
    }
}
