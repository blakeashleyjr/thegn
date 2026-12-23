//! Pure tailnet host-discovery: the `tailscale status --json` parser, the
//! candidate model, filtering, credential-free promotion, and the doctor-probe
//! summary — all substrate-free and unit-tested to the core coverage gate.
//!
//! This is the INBOUND direction of thegn's tailscale story: this machine is
//! already on a tailnet, so use that membership to *find* the user's other
//! machines as remote-host candidates for the existing `[host.<name>]` /
//! `SshTarget` stack. It is unrelated to (and never touches) the per-sandbox
//! egress VPN sidecar (`config_vpn` / `thegn_svc::vpn`) or the `tailscale serve`
//! ingress share — those mint identities; this one stores nothing.
//!
//! The subprocess that runs the local `tailscale` client is the I/O seam in
//! `thegn_svc::host_discovery`; everything here operates on captured bytes.
//!
//! **Trust boundary.** A device appearing in `tailscale status` proves tailnet
//! membership, nothing more — membership is not authorization. Candidates are
//! untrusted inventory: nothing here shell-interpolates a name, promotion is
//! always explicit, and a promoted host carries NO credential (Tailscale SSH /
//! the host's sshd + the tailnet ACLs authorize at connect time). The stable
//! [`HostCandidate::node_id`] is surfaced so a UI can show it beside the
//! MagicDNS name, mitigating a control-plane MagicDNS spoof.

use serde::{Deserialize, Serialize};

use crate::host_config::{HostConfig, HostReach};
use crate::remote::SshTarget;
use crate::seam::Availability;

/// The port Tailscale SSH (and plain sshd over a tailnet) listens on. A promoted
/// candidate is always a port-22 target — there is no per-node port in a tailnet.
pub const TAILNET_SSH_PORT: u16 = 22;

/// Bounded number of peers a single `status` capture may contribute, so a
/// pathological (or hostile) control plane can't make one discovery balloon
/// unboundedly. Far above any real tailnet.
pub const MAX_PEERS: usize = 10_000;

/// Whether a candidate advertises Tailscale SSH. `Unknown` is a first-class
/// answer: the status field that signals it (`sshHostKeys` / an ssh capability)
/// has drifted across client versions, so an older client that exposes none of
/// them is reported honestly as unknown rather than guessed as "no".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshAdvert {
    /// The node advertises Tailscale SSH (tailscaled intercepts `ssh <name>`).
    Advertised,
    /// The node exposes the signal fields but advertises no Tailscale SSH — a
    /// plain sshd over the tailnet may still answer.
    NotAdvertised,
    /// The client version does not expose the advertisement; unknown.
    Unknown,
}

impl SshAdvert {
    pub fn as_str(self) -> &'static str {
        match self {
            SshAdvert::Advertised => "advertised",
            SshAdvert::NotAdvertised => "not-advertised",
            SshAdvert::Unknown => "unknown",
        }
    }
}

/// The tailscaled backend state, as reported by `status`. Only a logged-in
/// state ([`BackendState::logged_in`]) yields usable peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendState {
    /// Up and logged in.
    Running,
    /// Coming up (transiently pre-`Running`); treated as logged in.
    Starting,
    /// Logged out — needs `tailscale up` / an interactive login.
    NeedsLogin,
    /// Stopped (`tailscale down`).
    Stopped,
    /// No state / never configured.
    NoState,
    /// Anything a newer client reports that we don't model.
    Other,
}

impl BackendState {
    fn parse(s: &str) -> Self {
        match s.trim() {
            "Running" => BackendState::Running,
            "Starting" => BackendState::Starting,
            "NeedsLogin" => BackendState::NeedsLogin,
            "Stopped" => BackendState::Stopped,
            "NoState" => BackendState::NoState,
            _ => BackendState::Other,
        }
    }

    /// Whether the client is logged in to a control plane (Tailscale or a
    /// headscale `login_server`) — the precondition for enumerating peers.
    pub fn logged_in(self) -> bool {
        matches!(self, BackendState::Running | BackendState::Starting)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            BackendState::Running => "running",
            BackendState::Starting => "starting",
            BackendState::NeedsLogin => "needs-login",
            BackendState::Stopped => "stopped",
            BackendState::NoState => "no-state",
            BackendState::Other => "other",
        }
    }
}

/// One discovered tailnet peer as a remote-host candidate. Untrusted inventory
/// (see the module docs): membership is not authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostCandidate {
    /// Short host name (`nuc`).
    pub name: String,
    /// MagicDNS FQDN with the trailing dot stripped (`nuc.tail1234.ts.net`).
    /// This is what a promoted host's `SshTarget` uses.
    pub fqdn: String,
    /// Reported OS (`linux`, `darwin`, `android`, …); empty when absent.
    pub os: String,
    pub online: bool,
    pub tags: Vec<String>,
    /// The stable tailnet node id (`nXXXX…`). Surfaced at promotion time so a
    /// MagicDNS-name spoof by a hostile control plane is visible.
    pub node_id: String,
    /// Whether the node advertises Tailscale SSH — honestly `Unknown` when the
    /// client version does not expose it.
    pub ssh: SshAdvert,
    /// Tailnet IPs (100.64/10 + IPv6); informational.
    pub tailnet_ips: Vec<String>,
}

impl HostCandidate {
    /// The **credential-free** ssh target a promotion produces: the MagicDNS
    /// FQDN on port 22 with NO identity file, password, token, jump host or
    /// stored secret of any kind. When the node runs Tailscale SSH, tailscaled
    /// intercepts the connection and the tailnet ACLs authorize it; a plain
    /// sshd over the tailnet rides the user's own ssh agent/config through the
    /// identical target. Either way thegn stores no credential.
    pub fn ssh_target(&self) -> SshTarget {
        SshTarget::plain(self.fqdn.clone(), TAILNET_SSH_PORT, false)
    }

    /// The `[host.<name>]`-shaped entry an explicit promotion writes: `reach =
    /// "ssh"`, the ssh sub-table pointing at the MagicDNS FQDN on port 22, and
    /// — by construction — no identity/secret and the default (`ask`) install
    /// consent. Returns `(slug, config)`; the caller may override the name.
    pub fn to_host_config(&self) -> (String, HostConfig) {
        // Slug the FQDN, matching `parse_host_target`'s convention so
        // `--promote nuc…` and `host add nuc.tail….ts.net` agree. Slugs are
        // not unique; `put_host_def` rejects a conflicting authority. Fall back
        // to the short name only for a degenerate empty FQDN.
        let base = if self.fqdn.trim().is_empty() {
            self.name.as_str()
        } else {
            self.fqdn.as_str()
        };
        let name = crate::util::slugify(base);
        let hc = HostConfig {
            reach: HostReach::Ssh,
            tailnet_node_id: Some(self.node_id.clone()),
            ssh: crate::config::EnvSshConfig {
                host: self.fqdn.clone(),
                port: TAILNET_SSH_PORT,
                ..crate::config::EnvSshConfig::default()
            },
            ..HostConfig::default()
        };
        (name, hc)
    }

    /// Whether `sel` names this candidate (its FQDN or short name, case-folded).
    /// A fully-qualified selector's trailing root dot (`nuc.tail….ts.net.`, as
    /// `tailscale status` prints `DNSName`) is ignored, like the stored FQDN's.
    pub fn matches(&self, sel: &str) -> bool {
        let s = sel.trim().trim_end_matches('.');
        !s.is_empty() && (self.fqdn.eq_ignore_ascii_case(s) || self.name.eq_ignore_ascii_case(s))
    }
}

/// A parsed `tailscale status --json` capture — control-plane-agnostic (a
/// headscale `login_server` produces the identical schema).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailnetStatus {
    pub backend_state: BackendState,
    /// The `tailscale` client version string (empty when absent).
    pub version: String,
    /// The tailnet name (`CurrentTailnet.Name`) — e.g. `you@github` or a
    /// headscale org — when present.
    pub tailnet_name: Option<String>,
    /// The MagicDNS suffix (`tail1234.ts.net`, or a headscale domain).
    pub magic_dns_suffix: Option<String>,
    /// The control URL, **if** this client version surfaces it in `status`
    /// (most do not — the probe reads `tailscale debug prefs` for it instead).
    pub control_url: Option<String>,
    /// This machine (never a discovery candidate; excluded from `peers`).
    pub self_node: Option<HostCandidate>,
    /// The peer devices — the host candidates. Sorted by FQDN for determinism.
    pub peers: Vec<HostCandidate>,
}

impl TailnetStatus {
    /// How many peers advertise Tailscale SSH, how many explicitly do not, and
    /// how many are unknown (old client). `(advertised, not_advertised, unknown)`.
    pub fn ssh_counts(&self) -> (usize, usize, usize) {
        let mut adv = 0;
        let mut no = 0;
        let mut unk = 0;
        for p in &self.peers {
            match p.ssh {
                SshAdvert::Advertised => adv += 1,
                SshAdvert::NotAdvertised => no += 1,
                SshAdvert::Unknown => unk += 1,
            }
        }
        (adv, no, unk)
    }
}

/// What went wrong turning `status` bytes into a [`TailnetStatus`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailnetParseError {
    /// The bytes were not valid JSON / not the expected shape.
    Json(String),
}

impl std::fmt::Display for TailnetParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TailnetParseError::Json(e) => {
                write!(f, "could not parse `tailscale status --json`: {e}")
            }
        }
    }
}

impl std::error::Error for TailnetParseError {}

// ── raw wire structs (private) ───────────────────────────────────────────────

#[derive(Deserialize)]
struct RawStatus {
    #[serde(rename = "Version")]
    version: Option<String>,
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "MagicDNSSuffix")]
    magic_dns_suffix: Option<String>,
    #[serde(rename = "CurrentTailnet")]
    current_tailnet: Option<RawTailnet>,
    /// Defensive: only some client versions emit a top-level `ControlURL`. The
    /// probe's authoritative source is `tailscale debug prefs` (see
    /// [`parse_prefs_control_url`]).
    #[serde(rename = "ControlURL")]
    control_url: Option<String>,
    #[serde(rename = "Self")]
    self_node: Option<RawPeer>,
    /// Capped at [`MAX_PEERS`] while deserializing (see `bounded_peers`), so
    /// a hostile capture can't make one parse hold millions of peers.
    #[serde(rename = "Peer", default, deserialize_with = "bounded_peers")]
    peer: Option<std::collections::BTreeMap<String, RawPeer>>,
}

/// Deserialize the `Peer` map keeping at most [`MAX_PEERS`] entries — the
/// lexicographically smallest keys, the same selection a full map followed by
/// `.take(MAX_PEERS)` would make — while holding no more than `MAX_PEERS + 1`
/// peer records at any point. Each value is validated as a `RawPeer`; values
/// outside the retained key range are dropped after parsing.
fn bounded_peers<'de, D>(
    de: D,
) -> Result<Option<std::collections::BTreeMap<String, RawPeer>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{MapAccess, Visitor};
    use std::collections::BTreeMap;

    struct Bounded;

    impl<'de> Visitor<'de> for Bounded {
        type Value = Option<BTreeMap<String, RawPeer>>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of peers or null")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            de: D2,
        ) -> Result<Self::Value, D2::Error> {
            de.deserialize_map(self)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out: BTreeMap<String, RawPeer> = BTreeMap::new();
            while let Some(key) = map.next_key::<String>()? {
                let retain = out.len() < MAX_PEERS
                    || out
                        .last_key_value()
                        .is_some_and(|(last, _)| key <= *last);
                let peer = map.next_value::<RawPeer>()?;
                if retain {
                    out.insert(key, peer);
                    if out.len() > MAX_PEERS {
                        out.pop_last();
                    }
                }
            }
            Ok(Some(out))
        }
    }

    de.deserialize_option(Bounded)
}

#[derive(Deserialize)]
struct RawTailnet {
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "MagicDNSSuffix")]
    magic_dns_suffix: Option<String>,
    #[serde(rename = "ControlURL")]
    control_url: Option<String>,
}

#[derive(Deserialize)]
struct RawPeer {
    #[serde(rename = "ID")]
    id: Option<String>,
    #[serde(rename = "PublicKey")]
    public_key: Option<String>,
    #[serde(rename = "HostName")]
    host_name: Option<String>,
    #[serde(rename = "DNSName")]
    dns_name: Option<String>,
    #[serde(rename = "OS")]
    os: Option<String>,
    #[serde(rename = "Online")]
    online: Option<bool>,
    #[serde(rename = "Tags")]
    tags: Option<Vec<String>>,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
    /// Newer clients: the node's advertised SSH host keys (present ⇒ the field
    /// exists; non-empty ⇒ Tailscale SSH advertised).
    #[serde(rename = "sshHostKeys")]
    ssh_host_keys: Option<Vec<String>>,
    /// Older clients: a flat capability list.
    #[serde(rename = "Capabilities")]
    capabilities: Option<Vec<String>>,
    /// Newer clients: a capability map keyed by cap name. Only the keys are
    /// read, so each value is fully validated and discarded (`Discard`) rather
    /// than built into a `serde_json::Value` tree per peer.
    #[serde(rename = "CapMap")]
    cap_map: Option<std::collections::BTreeMap<String, Discard>>,
}

/// Validates a value exactly like `serde_json::Value` would (strings decoded,
/// recursion limit enforced) but keeps nothing. Unlike `IgnoredAny`, which
/// takes serde_json's unchecked skip path, this walks the normal `deserialize_any`.
struct Discard;

impl<'de> Deserialize<'de> for Discard {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Discard;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Discard, E> {
                Ok(Discard)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Discard, E> {
                Ok(Discard)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Discard, E> {
                Ok(Discard)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Discard, E> {
                Ok(Discard)
            }
            fn visit_str<E>(self, _: &str) -> Result<Discard, E> {
                Ok(Discard)
            }
            fn visit_none<E>(self) -> Result<Discard, E> {
                Ok(Discard)
            }
            fn visit_unit<E>(self) -> Result<Discard, E> {
                Ok(Discard)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Discard, A::Error> {
                while seq.next_element::<Discard>()?.is_some() {}
                Ok(Discard)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Discard, A::Error> {
                while map.next_entry::<Discard, Discard>()?.is_some() {}
                Ok(Discard)
            }
        }
        de.deserialize_any(V)
    }
}

/// Does any capability name look like the Tailscale-SSH capability? The cap has
/// been spelled `tailscale.com/cap/ssh` and `https://tailscale.com/cap/ssh`
/// across versions, so match on the stable `cap/ssh` tail.
fn cap_is_ssh(cap: &str) -> bool {
    cap.contains("cap/ssh")
}

impl RawPeer {
    fn ssh_advert(&self) -> SshAdvert {
        // Any positive signal wins.
        let host_keys_positive = self.ssh_host_keys.as_ref().is_some_and(|k| !k.is_empty());
        let cap_map_positive = self
            .cap_map
            .as_ref()
            .is_some_and(|m| m.keys().any(|k| cap_is_ssh(k)));
        let caps_positive = self
            .capabilities
            .as_ref()
            .is_some_and(|c| c.iter().any(|cap| cap_is_ssh(cap)));
        if host_keys_positive || cap_map_positive || caps_positive {
            return SshAdvert::Advertised;
        }
        // No positive signal, but a signal field is present ⇒ genuinely off.
        if self.ssh_host_keys.is_some() || self.cap_map.is_some() || self.capabilities.is_some() {
            return SshAdvert::NotAdvertised;
        }
        // The client exposes nothing about SSH — unknown, not "no".
        SshAdvert::Unknown
    }

    fn into_candidate(self) -> HostCandidate {
        let fqdn = self
            .dns_name
            .as_deref()
            .map(|d| d.trim().trim_end_matches('.').to_string())
            .filter(|d| !d.is_empty())
            .or_else(|| {
                self.host_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let name = self
            .host_name
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| fqdn.split('.').next().unwrap_or_default().to_string());
        let ssh = self.ssh_advert();
        let node_id = self
            .id
            .filter(|s| !s.trim().is_empty())
            .or(self.public_key)
            .unwrap_or_default();
        HostCandidate {
            name,
            fqdn,
            os: self.os.unwrap_or_default(),
            online: self.online.unwrap_or(false),
            tags: self.tags.unwrap_or_default(),
            node_id,
            ssh,
            tailnet_ips: self.tailscale_ips.unwrap_or_default(),
        }
    }
}

/// Parse a `tailscale status --json` capture into a [`TailnetStatus`]. Pure:
/// operates only on the bytes. Peers are returned sorted by FQDN so the output
/// is deterministic (the wire `Peer` map is unordered).
pub fn parse_status_json(bytes: &str) -> Result<TailnetStatus, TailnetParseError> {
    let raw: RawStatus =
        serde_json::from_str(bytes).map_err(|e| TailnetParseError::Json(e.to_string()))?;
    let backend_state = raw
        .backend_state
        .as_deref()
        .map(BackendState::parse)
        .unwrap_or(BackendState::Other);
    let self_node = raw.self_node.map(RawPeer::into_candidate);
    let mut peers: Vec<HostCandidate> = raw
        .peer
        .unwrap_or_default()
        .into_values()
        .take(MAX_PEERS)
        .map(RawPeer::into_candidate)
        .collect();
    peers.sort_by(|a, b| a.fqdn.cmp(&b.fqdn).then_with(|| a.node_id.cmp(&b.node_id)));
    let tailnet = raw.current_tailnet;
    // Normalize BEFORE falling back: an empty/blank top-level field must not
    // mask the `CurrentTailnet` value.
    let opt = |s: Option<String>| s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let tailnet_name = opt(tailnet.as_ref().and_then(|t| t.name.clone()));
    let magic_dns_suffix = opt(raw.magic_dns_suffix)
        .or_else(|| opt(tailnet.as_ref().and_then(|t| t.magic_dns_suffix.clone())));
    let control_url = opt(raw.control_url).or_else(|| opt(tailnet.and_then(|t| t.control_url)));
    Ok(TailnetStatus {
        backend_state,
        version: raw.version.unwrap_or_default(),
        tailnet_name,
        magic_dns_suffix,
        control_url,
        self_node,
        peers,
    })
}

/// Pull the `ControlURL` out of a `tailscale debug prefs` capture — the
/// authoritative control-plane URL (a headscale `login_server` shows up here
/// verbatim). `None` when absent/empty or the bytes don't parse.
pub fn parse_prefs_control_url(bytes: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct RawPrefs {
        #[serde(rename = "ControlURL")]
        control_url: Option<String>,
        #[serde(rename = "Config")]
        config: Option<Box<RawPrefs>>,
    }
    let prefs: RawPrefs = serde_json::from_str(bytes).ok()?;
    // Normalize before falling back, so a blank top-level `ControlURL` does
    // not mask the nested `Config.ControlURL`.
    let norm = |u: Option<String>| u.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    norm(prefs.control_url).or_else(|| norm(prefs.config.and_then(|c| c.control_url)))
}

/// Filter candidates for display/promotion: drop offline peers when
/// `online_only`, and keep only those with a tag matching `tag_filter` (a glob
/// with `*`; empty ⇒ no tag filter). A candidate matches if ANY of its tags
/// matches. Never mutates its input; a caller that owns the candidates should
/// use [`retain_candidates`] instead, which keeps them without cloning.
pub fn filter_candidates(
    candidates: &[HostCandidate],
    online_only: bool,
    tag_filter: &str,
) -> Vec<HostCandidate> {
    let pat = tag_filter.trim();
    candidates
        .iter()
        .filter(|c| candidate_passes(c, online_only, pat))
        .cloned()
        .collect()
}

/// In-place [`filter_candidates`]: the same selection and order, applied to an
/// owned list, so the kept candidates are moved rather than cloned.
pub fn retain_candidates(candidates: &mut Vec<HostCandidate>, online_only: bool, tag_filter: &str) {
    let pat = tag_filter.trim();
    candidates.retain(|c| candidate_passes(c, online_only, pat));
}

fn candidate_passes(c: &HostCandidate, online_only: bool, pat: &str) -> bool {
    (!online_only || c.online)
        && (pat.is_empty() || c.tags.iter().any(|t| crate::grants::glob_match(pat, t)))
}

/// How much identifying detail the doctor-probe notes carry. `thegn doctor`
/// output gets pasted into issues, so the default is [`IdentityDetail::Redacted`]:
/// the tailnet name and the control URL become [`crate::redact::PLACEHOLDER`]
/// (both identify the user and their control server), and the notes name the
/// flag that prints them verbatim. [`IdentityDetail::Full`] is the explicit
/// `thegn doctor --full` (alias `--unredacted`) opt-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityDetail {
    /// Identifying names become the redaction placeholder; a trailing note
    /// names the flag that reveals them.
    Redacted,
    /// Identifying names print verbatim.
    Full,
}

/// The doctor-probe summary for a parsed status, derived purely so the seam's
/// `Probe` impl is a thin subprocess wrapper over this. `control_url` is the
/// authoritative value the probe fetched from `tailscale debug prefs` (falling
/// back to any URL the status itself carried). `detail` decides whether the
/// tailnet name and the control URL print verbatim ([`IdentityDetail::Full`])
/// or become the redaction placeholder ([`IdentityDetail::Redacted`] — the
/// paste-safe default; nothing identifying survives the default view).
///
/// - `Ready` — logged in and at least one peer advertises Tailscale SSH (or SSH
///   advertisement is unknown on this client version).
/// - `Degraded` — logged in and reachable, but every peer that reports its SSH
///   state advertises none: plain sshd over the tailnet is the named fallback.
/// - `Unavailable` — logged out / stopped, with the reason.
pub fn probe_summary(
    status: &TailnetStatus,
    control_url: Option<&str>,
    detail: IdentityDetail,
) -> (Availability, Vec<String>) {
    if !status.backend_state.logged_in() {
        let reason = match status.backend_state {
            BackendState::NeedsLogin => "tailscale is logged out (run `tailscale up`)".to_string(),
            BackendState::Stopped => "tailscale is stopped (run `tailscale up`)".to_string(),
            other => format!(
                "tailscale is not logged in (backend state: {})",
                other.as_str()
            ),
        };
        return (Availability::Unavailable(reason), Vec::new());
    }

    let (adv, no, unk) = status.ssh_counts();
    let mut notes = Vec::new();
    let mut redacted_any = false;
    if !status.version.is_empty() {
        notes.push(format!("client {}", status.version));
    }
    if let Some(name) = &status.tailnet_name {
        notes.push(match detail {
            IdentityDetail::Full => format!("tailnet: {name}"),
            IdentityDetail::Redacted => {
                redacted_any = true;
                format!("tailnet: {}", crate::redact::PLACEHOLDER)
            }
        });
    }
    // The control URL surfaces headscale deployments; honest when unknown.
    // The probe's prefs value wins; the status's own URL is the fallback.
    let control_url = control_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .or(status.control_url.as_deref());
    match control_url {
        Some(url) => notes.push(match detail {
            IdentityDetail::Full => format!("control URL: {url}"),
            IdentityDetail::Redacted => {
                redacted_any = true;
                format!("control URL: {}", crate::redact::PLACEHOLDER)
            }
        }),
        None => notes.push(
            "control URL: unknown (not exposed by `status`; see `tailscale debug prefs`)".into(),
        ),
    }
    notes.push(format!("{} peer(s)", status.peers.len()));
    notes.push(format!(
        "Tailscale SSH: {adv} advertised, {no} plain-sshd only, {unk} unknown"
    ));
    // The reveal is discoverable, not hidden: the row says how to print what it
    // withheld. Only when something actually was withheld — a row that carried
    // no identity must not claim a redaction.
    if redacted_any {
        notes.push(
            "tailnet identity redacted by default — `thegn doctor --full` (alias `--unredacted`) \
             prints the tailnet name and control URL"
                .into(),
        );
    }

    // Degraded only when SOMETHING is known and none of it advertises SSH; if
    // every peer is unknown (old client) or advertising is present, stay Ready.
    let availability = if adv == 0 && no > 0 {
        Availability::Degraded(
            "no peer advertises Tailscale SSH — plain sshd over the tailnet still works".into(),
        )
    } else {
        Availability::Ready
    };
    (availability, notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    // A logged-in Tailscale (SaaS control plane) capture: an SSH-advertising
    // server, an offline phone that explicitly advertises none, and an old-client
    // node that exposes no SSH signal at all. No top-level ControlURL (the common
    // case — the probe reads prefs for it).
    const TAILSCALE_STATUS: &str = r#"{
      "Version": "1.78.1-tabcdef",
      "BackendState": "Running",
      "TUN": true,
      "MagicDNSSuffix": "tail9a1b2.ts.net",
      "CurrentTailnet": {
        "Name": "blake@github",
        "MagicDNSSuffix": "tail9a1b2.ts.net",
        "MagicDNSEnabled": true
      },
      "Self": {
        "ID": "nSelf1",
        "PublicKey": "nodekey:aaa",
        "HostName": "studio",
        "DNSName": "studio.tail9a1b2.ts.net.",
        "OS": "linux",
        "Online": true,
        "TailscaleIPs": ["100.64.0.1"],
        "Tags": ["tag:workstation"]
      },
      "Peer": {
        "nodekey:bbb": {
          "ID": "nNuc1",
          "PublicKey": "nodekey:bbb",
          "HostName": "nuc",
          "DNSName": "nuc.tail9a1b2.ts.net.",
          "OS": "linux",
          "Online": true,
          "TailscaleIPs": ["100.64.0.2", "fd7a:115c:a1e0::2"],
          "Tags": ["tag:server", "tag:prod"],
          "sshHostKeys": ["ssh-ed25519 AAAAC3Nz root@nuc"]
        },
        "nodekey:ccc": {
          "ID": "nPhone1",
          "PublicKey": "nodekey:ccc",
          "HostName": "pixel",
          "DNSName": "pixel.tail9a1b2.ts.net.",
          "OS": "android",
          "Online": false,
          "TailscaleIPs": ["100.64.0.3"],
          "sshHostKeys": []
        },
        "nodekey:ddd": {
          "ID": "nOld1",
          "PublicKey": "nodekey:ddd",
          "HostName": "legacy",
          "DNSName": "legacy.tail9a1b2.ts.net.",
          "OS": "linux",
          "Online": true,
          "TailscaleIPs": ["100.64.0.4"]
        }
      }
    }"#;

    // A logged-in headscale capture: same schema, a self-hosted control URL, and
    // a peer that advertises SSH via the newer CapMap rather than sshHostKeys.
    const HEADSCALE_STATUS: &str = r#"{
      "Version": "1.76.0",
      "BackendState": "Running",
      "ControlURL": "https://headscale.example.com",
      "MagicDNSSuffix": "example.com",
      "CurrentTailnet": {
        "Name": "example.com",
        "MagicDNSSuffix": "example.com",
        "MagicDNSEnabled": true
      },
      "Self": {
        "ID": "nHs1",
        "HostName": "laptop",
        "DNSName": "laptop.example.com.",
        "OS": "linux",
        "Online": true
      },
      "Peer": {
        "nodekey:hs2": {
          "ID": "nHs2",
          "HostName": "buildbox",
          "DNSName": "buildbox.example.com.",
          "OS": "linux",
          "Online": true,
          "Tags": ["tag:ci"],
          "CapMap": { "https://tailscale.com/cap/ssh": [] }
        }
      }
    }"#;

    const LOGGED_OUT_STATUS: &str = r#"{
      "Version": "1.78.1",
      "BackendState": "NeedsLogin",
      "Peer": null
    }"#;

    const STOPPED_STATUS: &str = r#"{ "BackendState": "Stopped" }"#;

    const PREFS: &str = r#"{
      "ControlURL": "https://controlplane.tailscale.com",
      "RouteAll": false,
      "WantRunning": true
    }"#;

    fn parse(s: &str) -> TailnetStatus {
        parse_status_json(s).expect("valid status json")
    }

    #[test]
    fn parses_tailscale_capture_with_mixed_ssh_signals() {
        let st = parse(TAILSCALE_STATUS);
        assert_eq!(st.backend_state, BackendState::Running);
        assert!(st.backend_state.logged_in());
        assert_eq!(st.version, "1.78.1-tabcdef");
        assert_eq!(st.tailnet_name.as_deref(), Some("blake@github"));
        assert_eq!(st.magic_dns_suffix.as_deref(), Some("tail9a1b2.ts.net"));
        assert_eq!(st.control_url, None, "no ControlURL in this capture");
        // Self is parsed but not a candidate.
        assert_eq!(st.self_node.as_ref().unwrap().name, "studio");
        // Three peers, deterministically sorted by FQDN.
        let fqdns: Vec<&str> = st.peers.iter().map(|p| p.fqdn.as_str()).collect();
        assert_eq!(
            fqdns,
            [
                "legacy.tail9a1b2.ts.net",
                "nuc.tail9a1b2.ts.net",
                "pixel.tail9a1b2.ts.net"
            ]
        );
        let nuc = st.peers.iter().find(|p| p.name == "nuc").unwrap();
        assert_eq!(nuc.fqdn, "nuc.tail9a1b2.ts.net", "trailing dot stripped");
        assert!(nuc.online);
        assert_eq!(nuc.os, "linux");
        assert_eq!(nuc.node_id, "nNuc1");
        assert_eq!(nuc.tags, ["tag:server", "tag:prod"]);
        assert_eq!(nuc.ssh, SshAdvert::Advertised, "non-empty sshHostKeys");
        assert_eq!(nuc.tailnet_ips.len(), 2);
        let pixel = st.peers.iter().find(|p| p.name == "pixel").unwrap();
        assert!(!pixel.online);
        assert_eq!(
            pixel.ssh,
            SshAdvert::NotAdvertised,
            "sshHostKeys present-but-empty"
        );
        let legacy = st.peers.iter().find(|p| p.name == "legacy").unwrap();
        assert_eq!(
            legacy.ssh,
            SshAdvert::Unknown,
            "no ssh signal fields at all"
        );
        assert_eq!(st.ssh_counts(), (1, 1, 1));
    }

    #[test]
    fn parses_headscale_capture_same_seam() {
        let st = parse(HEADSCALE_STATUS);
        assert_eq!(st.backend_state, BackendState::Running);
        assert_eq!(st.tailnet_name.as_deref(), Some("example.com"));
        // Control URL is surfaced verbatim (this is how headscale shows up).
        assert_eq!(
            st.control_url.as_deref(),
            Some("https://headscale.example.com")
        );
        assert_eq!(st.peers.len(), 1);
        let bb = &st.peers[0];
        assert_eq!(bb.fqdn, "buildbox.example.com");
        assert_eq!(bb.ssh, SshAdvert::Advertised, "CapMap ssh cap");
        assert_eq!(bb.tags, ["tag:ci"]);
    }

    #[test]
    fn logged_out_and_stopped_are_not_logged_in() {
        let out = parse(LOGGED_OUT_STATUS);
        assert_eq!(out.backend_state, BackendState::NeedsLogin);
        assert!(!out.backend_state.logged_in());
        assert!(out.peers.is_empty(), "null Peer map ⇒ no candidates");
        let stopped = parse(STOPPED_STATUS);
        assert_eq!(stopped.backend_state, BackendState::Stopped);
        assert!(!stopped.backend_state.logged_in());
    }

    #[test]
    fn unknown_backend_and_missing_fields_degrade_gracefully() {
        // An unmodeled backend state + a peer that is nothing but a hostname.
        let st =
            parse(r#"{ "BackendState": "Frobnicating", "Peer": { "k": { "HostName": "bare" } } }"#);
        assert_eq!(st.backend_state, BackendState::Other);
        assert_eq!(st.version, "");
        assert_eq!(st.tailnet_name, None);
        let p = &st.peers[0];
        assert_eq!(p.name, "bare");
        assert_eq!(p.fqdn, "bare", "no DNSName ⇒ fall back to HostName");
        assert!(!p.online);
        assert_eq!(p.node_id, "", "no ID/PublicKey ⇒ empty (never panics)");
        assert_eq!(p.ssh, SshAdvert::Unknown);
    }

    #[test]
    fn public_key_is_the_node_id_fallback() {
        let st = parse(
            r#"{ "BackendState": "Running", "Peer": { "k": {
            "PublicKey": "nodekey:zzz", "HostName": "h", "DNSName": "h.ts.net."
        } } }"#,
        );
        assert_eq!(st.peers[0].node_id, "nodekey:zzz");
    }

    #[test]
    fn old_client_capability_list_advertises_ssh() {
        let st = parse(
            r#"{ "BackendState": "Running", "Peer": { "k": {
            "HostName": "srv", "DNSName": "srv.ts.net.",
            "Capabilities": ["https://tailscale.com/cap/ssh", "funnel"]
        } } }"#,
        );
        assert_eq!(st.peers[0].ssh, SshAdvert::Advertised);
        // Present capability list without the ssh cap ⇒ explicitly not advertised.
        let st2 = parse(
            r#"{ "BackendState": "Running", "Peer": { "k": {
            "HostName": "srv", "DNSName": "srv.ts.net.", "Capabilities": ["funnel"]
        } } }"#,
        );
        assert_eq!(st2.peers[0].ssh, SshAdvert::NotAdvertised);
    }

    #[test]
    fn malformed_json_is_a_typed_error() {
        let err = parse_status_json("not json at all").unwrap_err();
        assert!(matches!(err, TailnetParseError::Json(_)));
        assert!(err.to_string().contains("tailscale status"));
        // A JSON value of the wrong shape (array, not object) also errors.
        assert!(parse_status_json("[1,2,3]").is_err());
    }

    #[test]
    fn empty_object_is_valid_but_logged_out() {
        let st = parse_status_json("{}").unwrap();
        assert_eq!(st.backend_state, BackendState::Other);
        assert!(st.peers.is_empty());
        assert!(!st.backend_state.logged_in());
    }

    #[test]
    fn filter_online_only_and_tag_glob() {
        let st = parse(TAILSCALE_STATUS);
        // Default: online only, no tag filter ⇒ drops the offline phone.
        let online = filter_candidates(&st.peers, true, "");
        let names: Vec<&str> = online.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["legacy", "nuc"]);
        // Include offline.
        assert_eq!(filter_candidates(&st.peers, false, "").len(), 3);
        // Tag glob: only nuc carries tag:server / tag:prod.
        let servers = filter_candidates(&st.peers, false, "tag:server");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "nuc");
        let prod = filter_candidates(&st.peers, false, "tag:prod-*");
        assert!(prod.is_empty(), "prod-* does not match tag:prod");
        let any_tag = filter_candidates(&st.peers, false, "tag:*");
        assert_eq!(any_tag.len(), 1, "only nuc has any tag");
        // Whitespace-only filter is treated as no filter.
        assert_eq!(filter_candidates(&st.peers, false, "   ").len(), 3);
    }

    #[test]
    fn retain_candidates_matches_filter_without_cloning() {
        let st = parse(TAILSCALE_STATUS);
        for (online_only, tag) in [(true, ""), (false, ""), (false, "tag:server"), (true, "x*")] {
            let expected = filter_candidates(&st.peers, online_only, tag);
            let mut owned = st.peers.clone();
            let buffers: Vec<(String, *const u8)> = owned
                .iter()
                .map(|c| (c.fqdn.clone(), c.fqdn.as_ptr()))
                .collect();
            retain_candidates(&mut owned, online_only, tag);
            assert_eq!(owned, expected, "online_only={online_only} tag={tag:?}");
            // The kept candidates are the original allocations, moved not cloned.
            for c in &owned {
                let (_, ptr) = buffers.iter().find(|(f, _)| *f == c.fqdn).unwrap();
                assert_eq!(c.fqdn.as_ptr(), *ptr, "{} was reallocated", c.fqdn);
            }
        }
    }

    #[test]
    fn cap_map_values_are_skipped_not_materialized() {
        // Only CapMap keys decide the SSH advert; values are syntax-checked and
        // dropped while parsing instead of becoming a `serde_json::Value` tree.
        fn keys_only(_: Option<&std::collections::BTreeMap<String, Discard>>) {}
        let raw: RawPeer = serde_json::from_str(
            r#"{ "CapMap": { "https://tailscale.com/cap/ssh": [{"a": [1, 2, {"b": null}]}],
                 "funnel": {"nested": ["x", "y"]} } }"#,
        )
        .unwrap();
        keys_only(raw.cap_map.as_ref());
        assert_eq!(raw.cap_map.as_ref().map(|m| m.len()), Some(2));
        assert_eq!(raw.ssh_advert(), SshAdvert::Advertised);
        // A malformed value is still a parse error, not silently accepted.
        assert!(serde_json::from_str::<RawPeer>(r#"{ "CapMap": { "k": [1, } }"#).is_err());
    }

    #[test]
    fn cap_map_values_keep_full_validation() {
        let wrap = |v: &str| {
            format!(
                r#"{{"BackendState":"Running","Peer":{{"p":{{"HostName":"p","CapMap":{{"https://tailscale.com/cap/ssh":{v}}}}}}}}}"#
            )
        };
        // An unpaired surrogate escape is rejected, as it was with `Value`.
        assert!(matches!(
            parse_status_json(&wrap(r#""\uD800""#)),
            Err(TailnetParseError::Json(_))
        ));
        // Excessive nesting hits the recursion limit, as it did with `Value`.
        let deep = format!("{}{}", "[".repeat(150), "]".repeat(150));
        assert!(matches!(parse_status_json(&wrap(&deep)), Err(TailnetParseError::Json(_))));
        // A well-formed value still parses.
        assert!(parse_status_json(&wrap(r#"[{"a":[1,"x",null,true,1.5]}]"#)).is_ok());
    }

    #[test]
    fn promotion_is_credential_free() {
        let st = parse(TAILSCALE_STATUS);
        let nuc = st.peers.iter().find(|p| p.name == "nuc").unwrap();
        // The ssh target: MagicDNS FQDN, port 22, and NOTHING else.
        let t = nuc.ssh_target();
        assert_eq!(t.host, "nuc.tail9a1b2.ts.net");
        assert_eq!(t.port, TAILNET_SSH_PORT);
        assert!(!t.forward_agent);
        assert_eq!(t.identity, None, "no identity file");
        assert_eq!(t.ssh_config, None);
        assert_eq!(t.jump_host, None);
        assert!(t.extra_args.is_empty());
        // The [host.<name>]-shaped def: ssh reach, fqdn host, no secret, default
        // (ask) consent.
        let (name, hc) = nuc.to_host_config();
        assert_eq!(name, "nuc-tail9a1b2-ts-net");
        assert_eq!(hc.reach, HostReach::Ssh);
        assert_eq!(hc.ssh.host, "nuc.tail9a1b2.ts.net");
        assert_eq!(hc.ssh.port, 22);
        assert_eq!(hc.tailnet_node_id.as_deref(), Some(nuc.node_id.as_str()));
        assert!(hc.ssh.identity.is_empty(), "no stored identity");
        assert!(hc.ssh.jump_host.is_empty());
        assert!(hc.ssh.ssh_config.is_empty());
        assert_eq!(
            hc.install_runtime,
            crate::host_config::InstallConsent::Ask,
            "consent stays at the default — promotion never flips it"
        );
        assert!(hc.image.is_empty(), "no image override minted");
    }

    #[test]
    fn candidate_matches_by_name_or_fqdn_case_insensitively() {
        let st = parse(TAILSCALE_STATUS);
        let nuc = st.peers.iter().find(|p| p.name == "nuc").unwrap();
        assert!(nuc.matches("nuc"));
        assert!(nuc.matches("NUC"));
        assert!(nuc.matches("nuc.tail9a1b2.ts.net"));
        assert!(nuc.matches("  nuc.tail9a1b2.ts.net  "));
        assert!(!nuc.matches("pixel"));
    }

    #[test]
    fn candidate_matches_fqdn_with_trailing_root_dot() {
        // `tailscale status` prints DNSName with the root dot; a user pasting
        // it into `--promote` must still select the candidate.
        let st = parse(TAILSCALE_STATUS);
        let nuc = st.peers.iter().find(|p| p.name == "nuc").unwrap();
        assert!(nuc.matches("nuc.tail9a1b2.ts.net."));
        assert!(nuc.matches(" NUC.tail9a1b2.ts.net. "));
        assert!(!nuc.matches("."), "a bare dot names nothing");
        assert!(!nuc.matches(""), "an empty selector names nothing");
    }

    #[test]
    fn blank_top_level_fields_fall_back_to_current_tailnet() {
        let st = parse(
            r#"{ "BackendState": "Running", "MagicDNSSuffix": "", "ControlURL": "  ",
            "CurrentTailnet": { "Name": "t", "MagicDNSSuffix": "tail1.ts.net",
                                "ControlURL": "https://hs.example.org" } }"#,
        );
        assert_eq!(st.magic_dns_suffix.as_deref(), Some("tail1.ts.net"));
        assert_eq!(st.control_url.as_deref(), Some("https://hs.example.org"));
    }

    #[test]
    fn blank_top_level_prefs_control_url_falls_back_to_config() {
        assert_eq!(
            parse_prefs_control_url(
                r#"{"ControlURL":"","Config":{"ControlURL":"https://n.example"}}"#
            )
            .as_deref(),
            Some("https://n.example")
        );
    }

    #[test]
    fn probe_summary_falls_back_to_the_status_control_url() {
        // Documented: the prefs URL is authoritative, falling back to any URL
        // the status itself carried (headscale capture carries one).
        let st = parse(HEADSCALE_STATUS);
        let (_, notes) = probe_summary(&st, None, IdentityDetail::Full);
        let flat = notes.join("\n");
        assert!(
            flat.contains("control URL: https://headscale.example.com"),
            "{flat}"
        );
        let (_, notes) = probe_summary(&st, Some("https://prefs.example"), IdentityDetail::Full);
        let flat = notes.join("\n");
        assert!(
            flat.contains("control URL: https://prefs.example"),
            "{flat}"
        );
        assert!(!flat.contains("headscale.example.com"), "{flat}");
    }

    #[test]
    fn parse_prefs_extracts_control_url() {
        assert_eq!(
            parse_prefs_control_url(PREFS).as_deref(),
            Some("https://controlplane.tailscale.com")
        );
        // Headscale login server.
        assert_eq!(
            parse_prefs_control_url(r#"{"ControlURL":"https://hs.example.org "}"#).as_deref(),
            Some("https://hs.example.org")
        );
        // Nested under Config (an alternate prefs shape).
        assert_eq!(
            parse_prefs_control_url(r#"{"Config":{"ControlURL":"https://nested.example"}}"#)
                .as_deref(),
            Some("https://nested.example")
        );
        // Missing / empty / unparseable ⇒ None.
        assert_eq!(parse_prefs_control_url(r#"{"WantRunning":true}"#), None);
        assert_eq!(parse_prefs_control_url(r#"{"ControlURL":""}"#), None);
        assert_eq!(parse_prefs_control_url("nope"), None);
    }

    #[test]
    fn probe_summary_ready_when_ssh_advertised() {
        let st = parse(TAILSCALE_STATUS);
        let (avail, notes) = probe_summary(
            &st,
            Some("https://controlplane.tailscale.com"),
            IdentityDetail::Full,
        );
        assert!(avail.is_ready(), "one peer advertises SSH ⇒ Ready");
        assert!(notes.iter().any(|n| n.contains("tailnet: blake@github")));
        assert!(
            notes
                .iter()
                .any(|n| n.contains("control URL: https://controlplane.tailscale.com"))
        );
        assert!(notes.iter().any(|n| n.contains("3 peer(s)")));
        assert!(notes.iter().any(|n| n.contains("1 advertised")));
    }

    #[test]
    fn probe_summary_redacts_identity_by_default() {
        // The paste-safe default (THE-2682): neither the tailnet name nor the
        // control URL survives the default view, the triage facts do, and the
        // row names the flag that reveals what it withheld.
        let st = parse(TAILSCALE_STATUS);
        let (avail, notes) = probe_summary(
            &st,
            Some("https://controlplane.tailscale.com"),
            IdentityDetail::Redacted,
        );
        assert!(avail.is_ready(), "redaction never changes availability");
        let flat = notes.join("\n");
        assert!(flat.contains("tailnet: ***redacted***"), "{flat}");
        assert!(flat.contains("control URL: ***redacted***"), "{flat}");
        assert!(!flat.contains("blake@github"), "{flat}");
        assert!(!flat.contains("controlplane.tailscale.com"), "{flat}");
        assert!(flat.contains("client 1.78.1-tabcdef"), "{flat}");
        assert!(flat.contains("3 peer(s)"), "{flat}");
        assert!(flat.contains("1 advertised"), "{flat}");
        assert!(flat.contains("thegn doctor --full"), "{flat}");
        assert!(flat.contains("--unredacted"), "{flat}");
    }

    #[test]
    fn probe_summary_redacts_and_reveals_a_headscale_login() {
        // The headscale capture names its org in both places (`Name` and
        // `ControlURL`) — the default must redact both, `--full` shows both.
        let st = parse(HEADSCALE_STATUS);
        let (_, redacted) = probe_summary(&st, st.control_url.as_deref(), IdentityDetail::Redacted);
        let flat = redacted.join("\n");
        assert!(flat.contains("tailnet: ***redacted***"), "{flat}");
        assert!(flat.contains("control URL: ***redacted***"), "{flat}");
        assert!(!flat.contains("example.com"), "{flat}");
        assert!(flat.contains("1 peer(s)"), "{flat}");

        let (_, full) = probe_summary(&st, st.control_url.as_deref(), IdentityDetail::Full);
        let flat = full.join("\n");
        assert!(flat.contains("tailnet: example.com"), "{flat}");
        assert!(
            flat.contains("control URL: https://headscale.example.com"),
            "{flat}"
        );
        assert!(!flat.contains("redacted"), "{flat}");
    }

    #[test]
    fn probe_summary_without_identity_to_redact_claims_no_redaction() {
        // No tailnet name and no control URL ⇒ nothing identifying was
        // withheld, so the default view must not claim a redaction.
        let st = parse(r#"{ "BackendState": "Running", "Peer": {} }"#);
        let (avail, notes) = probe_summary(&st, None, IdentityDetail::Redacted);
        assert!(avail.is_ready());
        let flat = notes.join("\n");
        assert!(!flat.contains("redacted"), "{flat}");
        assert!(flat.contains("control URL: unknown"), "{flat}");
        assert!(flat.contains("0 peer(s)"), "{flat}");
    }

    #[test]
    fn probe_summary_degraded_when_nothing_advertises_ssh() {
        // Logged in, one peer that explicitly advertises no SSH, none unknown.
        let st = parse(
            r#"{ "BackendState": "Running", "CurrentTailnet": {"Name":"t"},
            "Peer": { "k": { "HostName": "x", "DNSName": "x.ts.net.", "sshHostKeys": [] } } }"#,
        );
        let (avail, notes) = probe_summary(&st, None, IdentityDetail::Full);
        match avail {
            Availability::Degraded(why) => assert!(why.contains("plain sshd")),
            other => panic!("{other:?}"),
        }
        // Control URL unknown is reported honestly.
        assert!(notes.iter().any(|n| n.contains("control URL: unknown")));
    }

    #[test]
    fn probe_summary_ready_when_all_unknown() {
        // Old client: everything unknown ⇒ not Degraded (we don't guess "no").
        let st = parse(
            r#"{ "BackendState": "Running",
            "Peer": { "k": { "HostName": "x", "DNSName": "x.ts.net." } } }"#,
        );
        let (avail, _) = probe_summary(&st, None, IdentityDetail::Full);
        assert!(avail.is_ready());
    }

    #[test]
    fn probe_summary_unavailable_when_logged_out_or_stopped() {
        let (avail, notes) = probe_summary(&parse(LOGGED_OUT_STATUS), None, IdentityDetail::Full);
        match avail {
            Availability::Unavailable(why) => assert!(why.contains("logged out")),
            other => panic!("{other:?}"),
        }
        assert!(notes.is_empty());
        let (avail, _) = probe_summary(&parse(STOPPED_STATUS), None, IdentityDetail::Full);
        match avail {
            Availability::Unavailable(why) => assert!(why.contains("stopped")),
            other => panic!("{other:?}"),
        }
        // An unmodeled non-logged-in state names itself.
        let (avail, _) = probe_summary(
            &parse(r#"{"BackendState":"NoState"}"#),
            None,
            IdentityDetail::Full,
        );
        assert!(avail.is_unavailable());
    }

    #[test]
    fn ssh_advert_and_backend_state_as_str() {
        assert_eq!(SshAdvert::Advertised.as_str(), "advertised");
        assert_eq!(SshAdvert::NotAdvertised.as_str(), "not-advertised");
        assert_eq!(SshAdvert::Unknown.as_str(), "unknown");
        assert_eq!(BackendState::Running.as_str(), "running");
        assert_eq!(BackendState::Starting.as_str(), "starting");
        assert!(BackendState::Starting.logged_in());
        assert_eq!(BackendState::NeedsLogin.as_str(), "needs-login");
        assert_eq!(BackendState::NoState.as_str(), "no-state");
        assert_eq!(BackendState::Other.as_str(), "other");
    }

    #[test]
    fn peer_count_is_bounded() {
        // Build a status with more than MAX_PEERS entries; parsing caps it.
        let mut peers = String::new();
        for i in 0..(MAX_PEERS + 50) {
            if i > 0 {
                peers.push(',');
            }
            write!(
                peers,
                r#""k{i}":{{"HostName":"h{i}","DNSName":"h{i}.ts.net."}}"#
            )
            .expect("writing to String cannot fail");
        }
        let json = format!(r#"{{"BackendState":"Running","Peer":{{{peers}}}}}"#);
        let st = parse_status_json(&json).unwrap();
        assert_eq!(st.peers.len(), MAX_PEERS);
    }

    /// THE-3484: the cap must bound what deserialization holds, not just the
    /// returned Vec — the raw `Peer` map itself stays within `MAX_PEERS`, and
    /// it keeps the same (lexicographically smallest) keys as before.
    #[test]
    fn raw_peer_map_is_capped_during_deserialization() {
        let mut peers = String::new();
        // Descending key order so every late entry evicts an earlier one.
        for i in (0..(MAX_PEERS + 50)).rev() {
            if !peers.is_empty() {
                peers.push(',');
            }
            write!(peers, r#""k{i:06}":{{"HostName":"h{i}"}}"#)
                .expect("writing to String cannot fail");
        }
        let json = format!(r#"{{"BackendState":"Running","Peer":{{{peers}}}}}"#);
        let raw: RawStatus = serde_json::from_str(&json).unwrap();
        let map = raw.peer.expect("peer map present");
        assert_eq!(map.len(), MAX_PEERS);
        assert_eq!(map.keys().next().map(String::as_str), Some("k000000"));
        let last = format!("k{:06}", MAX_PEERS - 1);
        assert_eq!(map.keys().next_back(), Some(&last));
        // Absent and null `Peer` still parse to `None`.
        let raw: RawStatus = serde_json::from_str(r#"{"Peer":null}"#).unwrap();
        assert!(raw.peer.is_none());
        let raw: RawStatus = serde_json::from_str("{}").unwrap();
        assert!(raw.peer.is_none());
    }

    #[test]
    fn capped_peer_map_still_rejects_malformed_peers_in_any_order() {
        for malformed_first in [false, true] {
            let mut peers = String::new();
            if malformed_first {
                peers.push_str(r#""z-malformed":{"Online":"yes"}"#);
            }
            for i in 0..MAX_PEERS {
                if !peers.is_empty() {
                    peers.push(',');
                }
                write!(peers, r#""k{i:06}":{{"HostName":"h{i}"}}"#)
                    .expect("writing to String cannot fail");
            }
            if !malformed_first {
                peers.push_str(r#", "z-malformed":{"Online":"yes"}"#);
            }
            let json = format!(r#"{{"BackendState":"Running","Peer":{{{peers}}}}}"#);
            assert!(
                matches!(parse_status_json(&json), Err(TailnetParseError::Json(_))),
                "malformed_first={malformed_first}"
            );
        }
    }

    #[test]
    fn capped_peer_map_keeps_last_duplicate_at_cutoff() {
        let mut peers = String::new();
        for i in 0..MAX_PEERS {
            if !peers.is_empty() {
                peers.push(',');
            }
            write!(peers, r#""k{i:06}":{{"HostName":"h{i}"}}"#)
                .expect("writing to String cannot fail");
        }
        let cutoff = MAX_PEERS - 1;
        write!(
            peers,
            r#", "k{cutoff:06}":{{"HostName":"replacement"}}, "z-outside":{{"HostName":"ignored"}}"#
        )
        .expect("writing to String cannot fail");
        let json = format!(r#"{{"BackendState":"Running","Peer":{{{peers}}}}}"#);
        let raw: RawStatus = serde_json::from_str(&json).unwrap();
        let map = raw.peer.expect("peer map present");
        assert_eq!(map.len(), MAX_PEERS);
        assert_eq!(
            map.get(&format!("k{cutoff:06}"))
                .and_then(|peer| peer.host_name.as_deref()),
            Some("replacement")
        );
    }
}
