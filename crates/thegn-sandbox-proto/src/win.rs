//! Versioned wire types and the bounded environment transport for the Windows
//! sandbox helper.
//!
//! Everything here is plain data plus JSON encoding: no OS calls, no process
//! handles, no logging. The helper makes the policy decisions (it refuses an
//! unknown [`WIN_PROTO_VERSION`] with exit 3 and a `.bat`/`.cmd` `argv[0]` with
//! exit 5); this crate only fixes the shapes both sides decode.
//!
//! Error values carry fixed strings and chunk indices only. A request carries
//! the explicit workload environment and, later, a proxy URL with a lease token,
//! so nothing in an error may echo request content (B30).

use serde::{Deserialize, Serialize};
use std::fmt;

/// Wire protocol version. The helper refuses any other value with exit 3.
pub const WIN_PROTO_VERSION: u32 = 1;

/// Environment-variable prefix for the numbered request chunks.
pub const REQ_ENV_PREFIX: &str = "THEGN_WINSB_REQ_";

/// Maximum size of one request chunk, in UTF-8 bytes.
pub const REQ_CHUNK_BYTES: usize = 8 * 1024;

/// Maximum size of the whole serialized request.
pub const REQ_MAX_BYTES: usize = 1 << 20;

/// A launch request, lowered by core and decoded by the helper.
///
/// `deny_unknown_fields` makes version skew fail closed: a field the helper
/// does not know is an error rather than something silently dropped.
///
/// `Debug` is written by hand: it prints environment variable names with their
/// values redacted and redacts `WinNetPolicy::ProxyOnly.proxy_url`, so neither
/// protected field leaks through a logged request (B30). Other fields such as
/// `argv` still print.
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WinSandboxRequest {
    /// Must equal [`WIN_PROTO_VERSION`]; the helper refuses anything else.
    pub version: u32,
    pub mode: WinMode,
    /// `argv[0]` is an absolute `.exe` resolved by thegn; never a `.bat`/`.cmd`.
    pub argv: Vec<String>,
    /// Absolute Windows path.
    pub cwd: String,
    /// Explicit workload environment; Unicode only.
    pub env: Vec<(String, String)>,
    #[serde(deserialize_with = "deserialize_request_job_limits")]
    pub job: WinJobLimits,
    /// `Some` iff `mode == WinMode::Mxc`.
    pub mxc: Option<WinMxcPolicy>,
    /// `Console` for panes; `Pipes` only for the egress service launch.
    pub stdio: WinStdio,
    /// PSEC container/profile name; `Some` only for the egress service launch.
    pub profile_name: Option<String>,
    pub status_path: Option<String>,
}

/// Placeholder printed by `Debug` in place of request content (B30).
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// `Debug` view of the workload environment: names only, values redacted.
struct RedactedEnv<'a>(&'a [(String, String)]);

impl fmt::Debug for RedactedEnv<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_map()
            .entries(self.0.iter().map(|(name, _)| (name, Redacted)))
            .finish()
    }
}

impl fmt::Debug for WinSandboxRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Destructure so a new field is a compile error here rather than
        // something that silently never reaches the redaction decision.
        let Self {
            version,
            mode,
            argv,
            cwd,
            env,
            job,
            mxc,
            stdio,
            profile_name,
            status_path,
        } = self;
        formatter
            .debug_struct("WinSandboxRequest")
            .field("version", version)
            .field("mode", mode)
            .field("argv", argv)
            .field("cwd", cwd)
            .field("env", &RedactedEnv(env))
            .field("job", job)
            .field("mxc", mxc)
            .field("stdio", stdio)
            .field("profile_name", profile_name)
            .field("status_path", status_path)
            .finish()
    }
}

impl WinSandboxRequest {
    /// Check the request's version, wire-shape and policy constraints.
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.version != WIN_PROTO_VERSION {
            return Err(ProtoError::UnsupportedVersion(self.version));
        }
        if (self.mode == WinMode::Mxc) != self.mxc.is_some() {
            return Err(ProtoError::InvalidRequest);
        }
        if matches!(self.job.cpu_rate, Some(rate) if !(1..=10_000).contains(&rate)) {
            return Err(ProtoError::InvalidRequest);
        }
        if self.argv.is_empty() {
            return Err(ProtoError::InvalidRequest);
        }
        if self.argv.iter().any(|arg| arg.contains('\0'))
            || has_control(&self.argv[0])
            || !is_absolute_windows_path(&self.argv[0])
        {
            return Err(ProtoError::InvalidRequest);
        }
        if !self.env.iter().all(|(name, value)| {
            !name.is_empty() && !name.contains('=') && !has_control(name) && !value.contains('\0')
        }) {
            return Err(ProtoError::InvalidRequest);
        }
        if !valid_absolute_path(&self.cwd) {
            return Err(ProtoError::InvalidRequest);
        }
        if self
            .profile_name
            .as_deref()
            .is_some_and(|name| name.is_empty() || has_control(name))
        {
            return Err(ProtoError::InvalidRequest);
        }
        if self.status_path.as_deref().is_some_and(has_control) {
            return Err(ProtoError::InvalidRequest);
        }
        if let Some(mxc) = &self.mxc {
            let fs = &mxc.fs;
            if !fs.read_write.iter().all(|path| valid_absolute_path(path))
                || !fs.read_only.iter().all(|path| valid_absolute_path(path))
                || !fs.deny.iter().all(|path| valid_absolute_path(path))
                || !fs.enumerate.iter().all(|path| valid_absolute_path(path))
            {
                return Err(ProtoError::InvalidRequest);
            }
            match &mxc.net {
                WinNetPolicy::None | WinNetPolicy::Open => {}
                WinNetPolicy::Outbound { deny, .. } => {
                    if deny.iter().any(|cidr| cidr.is_empty() || has_control(cidr)) {
                        return Err(ProtoError::InvalidRequest);
                    }
                }
                WinNetPolicy::ProxyOnly { proxy_url, peer } => {
                    if proxy_url.is_empty()
                        || has_control(proxy_url)
                        || peer
                            .as_deref()
                            .is_some_and(|peer| peer.is_empty() || has_control(peer))
                    {
                        return Err(ProtoError::InvalidRequest);
                    }
                }
            }
        }
        Ok(())
    }
}

fn has_control(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn valid_absolute_path(path: &str) -> bool {
    !has_control(path) && is_absolute_windows_path(path)
}

fn is_absolute_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    match path
        .strip_prefix("\\\\")
        .or_else(|| path.strip_prefix("//"))
    {
        Some(rest) => !rest.is_empty() && !rest.starts_with(['\\', '/']),
        None => false,
    }
}

/// Which containment mechanism the helper applies.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WinMode {
    Job,
    Mxc,
}

/// How the workload's standard handles are provided.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WinStdio {
    Console,
    Pipes,
}

/// Job Object limits. `None` means the limit is not set.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct WinJobLimits {
    /// `JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP` in 1/100 percent of ALL logical
    /// CPUs, in `1..=10000`.
    pub cpu_rate: Option<u16>,
    /// `JOB_OBJECT_LIMIT_JOB_MEMORY`: memory committed by the job, which is not
    /// the job's resident set size.
    pub job_commit_bytes: Option<u64>,
    /// `JOB_OBJECT_LIMIT_ACTIVE_PROCESS`: a process count, not a thread count.
    pub active_processes: Option<u32>,
    pub ui: WinUiRestrictions,
}

/// `JOBOBJECT_BASIC_UI_RESTRICTIONS` bits, one field per `JOB_OBJECT_UILIMIT_*`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct WinUiRestrictions {
    pub read_clipboard: bool,
    pub write_clipboard: bool,
    pub desktop: bool,
    pub display_settings: bool,
    pub exit_windows: bool,
    pub global_atoms: bool,
    pub system_parameters: bool,
    pub handles: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestWinJobLimits {
    cpu_rate: Option<u16>,
    job_commit_bytes: Option<u64>,
    active_processes: Option<u32>,
    ui: RequestWinUiRestrictions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestWinUiRestrictions {
    read_clipboard: bool,
    write_clipboard: bool,
    desktop: bool,
    display_settings: bool,
    exit_windows: bool,
    global_atoms: bool,
    system_parameters: bool,
    handles: bool,
}

fn deserialize_request_job_limits<'de, D>(deserializer: D) -> Result<WinJobLimits, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let limits = RequestWinJobLimits::deserialize(deserializer)?;
    let ui = limits.ui;
    Ok(WinJobLimits {
        cpu_rate: limits.cpu_rate,
        job_commit_bytes: limits.job_commit_bytes,
        active_processes: limits.active_processes,
        ui: WinUiRestrictions {
            read_clipboard: ui.read_clipboard,
            write_clipboard: ui.write_clipboard,
            desktop: ui.desktop,
            display_settings: ui.display_settings,
            exit_windows: ui.exit_windows,
            global_atoms: ui.global_atoms,
            system_parameters: ui.system_parameters,
            handles: ui.handles,
        },
    })
}

/// AppContainer/PSEC policy for a `WinMode::Mxc` launch.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WinMxcPolicy {
    pub fs: WinFsPolicy,
    pub net: WinNetPolicy,
    /// The helper may only apply `fs.deny` if the PSEC schema supports it.
    pub require_fs_deny: bool,
}

/// PSEC filesystem policy. Paths are absolute Windows paths.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WinFsPolicy {
    pub read_write: Vec<String>,
    pub read_only: Vec<String>,
    pub deny: Vec<String>,
    /// PSEC `fs_enumerate` paths (schema 1.1).
    pub enumerate: Vec<String>,
}

/// PSEC network policy, tagged by `kind` so an unknown policy fails closed.
/// Deserialization checks fields per variant, including unit variants.
///
/// `Debug` is written by hand: `proxy_url` may carry a lease token, so it is
/// never printed (B30).
#[derive(Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum WinNetPolicy {
    /// Egress deny, ingress deny, host loopback deny.
    None,
    /// `network = "host"`: all network traffic allowed.
    Open,
    /// `network = "nat"`: egress allowed minus the CIDR denies.
    Outbound {
        deny: Vec<String>,
        host_loopback: bool,
    },
    /// Egress through the local proxy only. With a `peer` the policy is
    /// identity-scoped and host loopback is denied; without one it is
    /// identity-less and host loopback is allowed.
    ProxyOnly {
        proxy_url: String,
        peer: Option<String>,
    },
}

impl fmt::Debug for WinNetPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => formatter.write_str("None"),
            Self::Open => formatter.write_str("Open"),
            Self::Outbound {
                deny,
                host_loopback,
            } => formatter
                .debug_struct("Outbound")
                .field("deny", deny)
                .field("host_loopback", host_loopback)
                .finish(),
            Self::ProxyOnly { proxy_url: _, peer } => formatter
                .debug_struct("ProxyOnly")
                .field("proxy_url", &Redacted)
                .field("peer", peer)
                .finish(),
        }
    }
}

struct NetworkPolicyFields;

impl<'de> serde::de::Visitor<'de> for NetworkPolicyFields {
    type Value = serde_json::Map<String, serde_json::Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a network policy object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut fields: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let value: serde_json::Value = map.next_value()?;
            if fields.insert(key, value).is_some() {
                return Err(<A::Error as serde::de::Error>::custom(
                    "duplicate network policy field",
                ));
            }
        }
        Ok(fields)
    }
}

impl<'de> Deserialize<'de> for WinNetPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        let mut fields = serde::Deserializer::deserialize_map(deserializer, NetworkPolicyFields)?;
        let kind = fields
            .remove("kind")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| D::Error::custom("network policy kind is missing or invalid"))?;

        let allowed = match kind.as_str() {
            "none" | "open" => &[][..],
            "outbound" => &["deny", "host_loopback"][..],
            "proxy-only" => &["proxy_url", "peer"][..],
            _ => return Err(D::Error::custom("unknown network policy kind")),
        };
        if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
            return Err(D::Error::custom("unknown network policy field"));
        }

        match kind.as_str() {
            "none" => Ok(Self::None),
            "open" => Ok(Self::Open),
            "outbound" => {
                let deny = serde_json::from_value(take_network_field(&mut fields, "deny")?)
                    .map_err(D::Error::custom)?;
                let host_loopback =
                    serde_json::from_value(take_network_field(&mut fields, "host_loopback")?)
                        .map_err(D::Error::custom)?;
                Ok(Self::Outbound {
                    deny,
                    host_loopback,
                })
            }
            "proxy-only" => {
                let proxy_url =
                    serde_json::from_value(take_network_field(&mut fields, "proxy_url")?)
                        .map_err(D::Error::custom)?;
                let peer = fields
                    .remove("peer")
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(D::Error::custom)?
                    .unwrap_or(None);
                Ok(Self::ProxyOnly { proxy_url, peer })
            }
            _ => Err(D::Error::custom("unknown network policy kind")),
        }
    }
}

fn take_network_field<E>(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<serde_json::Value, E>
where
    E: serde::de::Error,
{
    fields
        .remove(key)
        .ok_or_else(|| E::custom(format!("network policy field {key} is missing")))
}

/// What the helper's capability probe found on this machine.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct WinProbeReport {
    pub version: u32,
    pub os: WinOsVersion,
    /// Whether Job Objects are available at all.
    pub job_objects: bool,
    /// Whether CPU rate control also applies inside a nested job. Filled by
    /// WS06-P1-06; `None` means unknown.
    pub cpu_rate_nested: Option<bool>,
    /// Fixed, non-remote drive roots the workload may map.
    pub local_volumes: Vec<String>,
    pub psec: PsecSupport,
}

/// The running Windows version, including the UBR (patch) revision.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct WinOsVersion {
    pub major: u32,
    pub minor: u32,
    pub build: u32,
    pub ubr: u32,
    pub server: bool,
    pub edition: String,
}

/// Which PSEC behaviours the probe proved on this machine.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct PsecSupport {
    pub exports: bool,
    pub schema_1_0: bool,
    pub schema_1_1: bool,
    pub create_close_ok: bool,
    pub fs_deny: bool,
    pub identityless_loopback_proxy: bool,
    /// A request-aware probe accepted an identity-scoped proxy policy.
    pub proxy_peer: bool,
    /// Fixed-shape diagnostic string; never request content.
    pub error: Option<String>,
}

/// What the helper applied and what it had to degrade, written to `status_path`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct HelperStatus {
    pub version: u32,
    pub mode: WinMode,
    pub child_pid: u32,
    /// What `SetInformationJobObject` accepted, which may be less than requested.
    pub applied: WinJobLimits,
    /// Degradations such as `ui-limits-rejected-on-nested-job` or
    /// `job-wait-timeout`.
    pub degraded: Vec<String>,
    /// `Some` only for the egress service launch.
    pub peer: Option<PeerIdentity>,
}

/// The AppContainer identity and user SID a proxied launch ran as.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PeerIdentity {
    pub profile: String,
    pub sid: String,
}

/// A request-transport failure. Renderings are fixed strings or indices only, so
/// a failure never prints request content (B30).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtoError {
    /// The serialized request, or the reassembled chunks, exceeds [`REQ_MAX_BYTES`].
    RequestTooLarge,
    /// No `THEGN_WINSB_REQ_*` entry was present.
    MissingRequest,
    /// A request-prefixed entry's suffix is not a decimal chunk index.
    InvalidChunkKey,
    /// Two entries named the same chunk index.
    DuplicateChunk(usize),
    /// The chunk indices are not contiguous from zero.
    MissingChunk(usize),
    /// One chunk exceeds [`REQ_CHUNK_BYTES`].
    ChunkTooLarge(usize),
    /// The reassembled chunks are not a well-formed [`WinSandboxRequest`].
    InvalidJson,
    /// A decoded request violates a sandbox policy constraint.
    InvalidRequest,
    /// The request declared a protocol version this build does not speak.
    UnsupportedVersion(u32),
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequestTooLarge => {
                write!(f, "sandbox request exceeds {REQ_MAX_BYTES} bytes")
            }
            Self::MissingRequest => write!(f, "sandbox request environment is missing"),
            Self::InvalidChunkKey => {
                write!(f, "sandbox request chunk name is not a decimal index")
            }
            Self::DuplicateChunk(index) => {
                write!(f, "sandbox request chunk {index} is duplicated")
            }
            Self::MissingChunk(index) => write!(f, "sandbox request chunk {index} is missing"),
            Self::ChunkTooLarge(index) => {
                write!(
                    f,
                    "sandbox request chunk {index} exceeds {REQ_CHUNK_BYTES} bytes"
                )
            }
            Self::InvalidJson => write!(f, "sandbox request JSON is invalid"),
            Self::InvalidRequest => write!(f, "sandbox request policy constraints are invalid"),
            Self::UnsupportedVersion(version) => {
                write!(f, "sandbox protocol version {version} is unsupported")
            }
        }
    }
}

impl std::error::Error for ProtoError {}

/// Serialize `req` into numbered environment entries the helper can receive.
///
/// Chunks end only on Unicode scalar boundaries, so Windows converting each
/// value to UTF-16 never meets a split character or half a surrogate pair.
pub fn encode_request_env(req: &WinSandboxRequest) -> Result<Vec<(String, String)>, ProtoError> {
    let json = serde_json::to_string(req).map_err(|_| ProtoError::InvalidJson)?;
    if json.len() > REQ_MAX_BYTES {
        return Err(ProtoError::RequestTooLarge);
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    while start < json.len() {
        let mut end = (start + REQ_CHUNK_BYTES).min(json.len());
        while !json.is_char_boundary(end) {
            end -= 1;
        }
        let index = chunks.len();
        chunks.push((
            format!("{REQ_ENV_PREFIX}{index}"),
            json[start..end].to_owned(),
        ));
        start = end;
    }
    Ok(chunks)
}

/// Remove every request-prefixed entry from `env` and decode the request.
///
/// The entries are removed before any validation runs, including on malformed
/// transports, so the caller can hand the remaining `env` to the workload
/// without leaking the request or the proxy URL into it.
///
/// Windows environment names are case-insensitive, so the scrub is too.
pub fn decode_request_env(
    env: &mut Vec<(String, String)>,
) -> Result<WinSandboxRequest, ProtoError> {
    let Scrubbed {
        chunks: mut numbered,
        seen,
        error,
    } = scrub_request_chunks(env);

    if seen == 0 {
        return Err(ProtoError::MissingRequest);
    }
    if seen > REQ_MAX_CHUNKS {
        return Err(ProtoError::RequestTooLarge);
    }
    if let Some(error) = error {
        return Err(error);
    }
    numbered.sort_unstable_by_key(|(index, _)| *index);
    if let Some(pair) = numbered.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(ProtoError::DuplicateChunk(pair[0].0));
    }

    let total_len: usize = numbered.iter().map(|(_, value)| value.len()).sum();
    let mut json = String::with_capacity(total_len);
    for (expected, (index, value)) in numbered.into_iter().enumerate() {
        if index != expected {
            return Err(ProtoError::MissingChunk(expected));
        }
        if json.len() + value.len() > REQ_MAX_BYTES {
            return Err(ProtoError::RequestTooLarge);
        }
        json.push_str(&value);
    }

    // Read the version leniently first: a newer request that also adds fields
    // must report UnsupportedVersion, not InvalidJson, so the helper can take
    // its version-mismatch exit.
    #[derive(serde::Deserialize)]
    struct VersionProbe {
        version: u32,
    }
    let probe: VersionProbe = serde_json::from_str(&json).map_err(|_| ProtoError::InvalidJson)?;
    if probe.version != WIN_PROTO_VERSION {
        return Err(ProtoError::UnsupportedVersion(probe.version));
    }
    let request: WinSandboxRequest =
        serde_json::from_str(&json).map_err(|_| ProtoError::InvalidJson)?;
    request.validate()?;
    Ok(request)
}

/// The most chunks a transport may carry. The encoder ends a chunk on a char
/// boundary, so a chunk can be up to three bytes short of [`REQ_CHUNK_BYTES`];
/// bounding the count by that shortest chunk means the decoder never refuses
/// its own encoder's output. The total-size check still applies.
const REQ_MAX_CHUNKS: usize = REQ_MAX_BYTES.div_ceil(REQ_CHUNK_BYTES - 3);

/// What the scrub pass kept of the request-prefixed entries.
struct Scrubbed {
    /// The accepted chunks in environment order: at most [`REQ_MAX_CHUNKS`]
    /// values of at most [`REQ_CHUNK_BYTES`] each.
    chunks: Vec<(usize, String)>,
    /// How many request-prefixed entries the environment held.
    seen: usize,
    /// The first malformed entry among the first [`REQ_MAX_CHUNKS`], if any.
    error: Option<ProtoError>,
}

/// Remove every request-prefixed entry from `env`, keeping only what a valid
/// transport could contain.
///
/// The count and per-value bounds are enforced here, as each entry is removed,
/// so a hostile environment full of large prefixed variables is dropped entry
/// by entry: nothing past the bounds, and nothing after the first malformed
/// entry, is retained or copied.
fn scrub_request_chunks(env: &mut Vec<(String, String)>) -> Scrubbed {
    let mut scrubbed = Scrubbed {
        chunks: Vec::new(),
        seen: 0,
        error: None,
    };
    env.retain_mut(|(name, value)| {
        let Some(suffix) = chunk_index(name) else {
            return true;
        };
        scrubbed.seen += 1;
        if scrubbed.error.is_none() && scrubbed.seen <= REQ_MAX_CHUNKS {
            match parse_chunk_key(suffix) {
                None => scrubbed.error = Some(ProtoError::InvalidChunkKey),
                Some(index) if value.len() > REQ_CHUNK_BYTES => {
                    scrubbed.error = Some(ProtoError::ChunkTooLarge(index));
                }
                Some(index) => scrubbed.chunks.push((index, std::mem::take(value))),
            }
        }
        false
    });
    if scrubbed.error.is_some() || scrubbed.seen > REQ_MAX_CHUNKS {
        scrubbed.chunks = Vec::new();
    }
    scrubbed
}

/// A chunk key's decimal index, or `None` when the suffix is not digits only.
fn parse_chunk_key(suffix: &str) -> Option<usize> {
    // `usize::from_str` accepts a leading `+`; a chunk key is digits only.
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok()
}

/// The chunk-index suffix of a request-named environment entry, if `name` names
/// one. Names are matched case-insensitively, as the Windows environment is.
fn chunk_index(name: &str) -> Option<&str> {
    let prefix = name.get(..REQ_ENV_PREFIX.len())?;
    if prefix.eq_ignore_ascii_case(REQ_ENV_PREFIX) {
        name.get(REQ_ENV_PREFIX.len()..)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> WinSandboxRequest {
        WinSandboxRequest {
            version: WIN_PROTO_VERSION,
            mode: WinMode::Mxc,
            argv: vec![r"C:\work\app.exe".to_owned(), "a value".to_owned()],
            cwd: r"C:\work".to_owned(),
            env: vec![("UNICODE".to_owned(), "snowman ☃".to_owned())],
            job: WinJobLimits::default(),
            mxc: Some(WinMxcPolicy {
                fs: WinFsPolicy {
                    read_write: vec![r"C:\work".to_owned()],
                    ..WinFsPolicy::default()
                },
                net: WinNetPolicy::ProxyOnly {
                    proxy_url: "http://127.0.0.1:1234".to_owned(),
                    peer: Some("profile-a".to_owned()),
                },
                require_fs_deny: true,
            }),
            stdio: WinStdio::Console,
            profile_name: None,
            status_path: Some(r"C:\work\status.json".to_owned()),
        }
    }

    /// B30: `{:?}` and `{:#?}` of a request must not print environment values
    /// or the proxy URL (which may carry a lease token), at any nesting level.
    #[test]
    fn debug_redacts_env_values_and_proxy_url() {
        let mut request = fixture();
        request.env = vec![
            ("API_TOKEN".to_owned(), "env-secret-value".to_owned()),
            ("EMPTY".to_owned(), String::new()),
        ];
        let net = WinNetPolicy::ProxyOnly {
            proxy_url: "http://lease-token-secret@127.0.0.1:1234".to_owned(),
            peer: Some("profile-a".to_owned()),
        };
        request.mxc.as_mut().unwrap().net = net.clone();

        let mxc = request.mxc.clone().unwrap();
        let outputs = [
            format!("{request:?}"),
            format!("{request:#?}"),
            format!("{mxc:?}"),
            format!("{net:?}"),
            format!("{net:#?}"),
        ];
        for output in &outputs {
            assert!(!output.contains("env-secret-value"), "{output}");
            assert!(!output.contains("lease-token-secret"), "{output}");
            assert!(!output.contains("127.0.0.1"), "{output}");
            assert!(output.contains("proxy_url: <redacted>"), "{output}");
            // Non-secret structure stays visible for diagnostics.
            assert!(output.contains("profile-a"), "{output}");
        }
        let compact = &outputs[0];
        assert!(
            compact.contains(r#"env: {"API_TOKEN": <redacted>, "EMPTY": <redacted>}"#),
            "{compact}"
        );
        assert!(compact.contains(r#"C:\\work\\app.exe"#), "{compact}");
        assert!(compact.contains("status_path"), "{compact}");
    }

    /// The hand-written `Debug` keeps the derive's shape for policies that
    /// carry no secret.
    #[test]
    fn debug_of_secretless_net_policies_matches_derive_shape() {
        assert_eq!(format!("{:?}", WinNetPolicy::None), "None");
        assert_eq!(format!("{:?}", WinNetPolicy::Open), "Open");
        assert_eq!(
            format!(
                "{:?}",
                WinNetPolicy::Outbound {
                    deny: vec!["10.0.0.0/8".to_owned()],
                    host_loopback: false,
                }
            ),
            r#"Outbound { deny: ["10.0.0.0/8"], host_loopback: false }"#
        );
    }

    /// Chunk a raw JSON document the way [`encode_request_env`] chunks a request,
    /// so a test can build a transport no encoder would produce.
    fn chunk_json(json: &str) -> Vec<(String, String)> {
        let mut chunks = Vec::new();
        let mut start = 0;
        while start < json.len() {
            let mut end = (start + REQ_CHUNK_BYTES).min(json.len());
            while !json.is_char_boundary(end) {
                end -= 1;
            }
            let index = chunks.len();
            chunks.push((
                format!("{REQ_ENV_PREFIX}{index}"),
                json[start..end].to_owned(),
            ));
            start = end;
        }
        chunks
    }

    #[test]
    fn request_env_roundtrip_large() {
        let mut request = fixture();
        request.env = vec![("BIG".to_owned(), "x".repeat(900 * 1024))];
        let chunks = encode_request_env(&request).unwrap();
        assert!(chunks.len() > 100, "expected a multi-chunk transport");
        assert!(
            chunks
                .iter()
                .all(|(_, chunk)| chunk.len() <= REQ_CHUNK_BYTES)
        );
        assert_eq!(chunks[0].0, format!("{REQ_ENV_PREFIX}0"));

        let mut env = vec![("KEEP".to_owned(), "value".to_owned())];
        env.extend(chunks);
        assert_eq!(decode_request_env(&mut env).unwrap(), request);
        assert_eq!(env, [("KEEP".to_owned(), "value".to_owned())]);
    }

    #[test]
    fn request_env_chunks_stay_on_unicode_boundaries() {
        let mut request = fixture();
        request.env = vec![("SNOW".to_owned(), "☃".repeat(REQ_CHUNK_BYTES))];
        let chunks = encode_request_env(&request).unwrap();
        assert!(chunks.len() > 1);
        let mut env = chunks;
        assert_eq!(decode_request_env(&mut env).unwrap(), request);
    }

    #[test]
    fn request_env_rejects_missing_chunk() {
        let mut request = fixture();
        request.env = vec![("BIG".to_owned(), "x".repeat(REQ_CHUNK_BYTES * 4))];
        let mut env = encode_request_env(&request).unwrap();
        assert!(env.len() > 3);
        env.remove(3);
        assert_eq!(
            decode_request_env(&mut env),
            Err(ProtoError::MissingChunk(3))
        );
        assert!(
            env.is_empty(),
            "a failed decode must still scrub the transport"
        );
    }

    #[test]
    fn request_env_rejects_duplicate_chunk() {
        let mut request = fixture();
        request.env = vec![("BIG".to_owned(), "x".repeat(REQ_CHUNK_BYTES * 2))];
        let mut env = encode_request_env(&request).unwrap();
        env[1].0 = format!("{REQ_ENV_PREFIX}0");
        assert_eq!(
            decode_request_env(&mut env),
            Err(ProtoError::DuplicateChunk(0))
        );
    }

    #[test]
    fn request_env_scrubs() {
        let mut request = fixture();
        request.env = vec![("BIG".to_owned(), "x".repeat(REQ_CHUNK_BYTES * 3))];
        let mut env = vec![("KEEP".to_owned(), "value".to_owned())];
        env.extend(encode_request_env(&request).unwrap());
        // Windows environment names are case-insensitive; so is the scrub.
        env[1].0.make_ascii_lowercase();
        assert_eq!(decode_request_env(&mut env).unwrap(), request);
        assert_eq!(env, [("KEEP".to_owned(), "value".to_owned())]);
    }

    #[test]
    fn scrub_bounds_what_a_hostile_environment_can_make_it_hold() {
        // Far more prefixed entries than a transport may carry, every value
        // over the per-chunk bound, and a long non-numeric key.
        let huge = "x".repeat(REQ_CHUNK_BYTES * 4);
        let mut env = vec![("KEEP".to_owned(), "value".to_owned())];
        env.extend((0..REQ_MAX_CHUNKS * 3).map(|i| (format!("{REQ_ENV_PREFIX}{i}"), huge.clone())));
        env.push((
            format!("{REQ_ENV_PREFIX}{}", "k".repeat(4096)),
            huge.clone(),
        ));
        let scrubbed = scrub_request_chunks(&mut env);
        assert_eq!(scrubbed.seen, REQ_MAX_CHUNKS * 3 + 1);
        assert!(scrubbed.chunks.is_empty(), "no overflow value is retained");
        assert_eq!(env, [("KEEP".to_owned(), "value".to_owned())]);

        // Well-formed chunks past the count bound are discarded too.
        let mut env: Vec<_> = (0..REQ_MAX_CHUNKS + 50)
            .map(|i| (format!("{REQ_ENV_PREFIX}{i}"), "x".repeat(REQ_CHUNK_BYTES)))
            .collect();
        let scrubbed = scrub_request_chunks(&mut env);
        assert_eq!(scrubbed.seen, REQ_MAX_CHUNKS + 50);
        assert!(scrubbed.chunks.is_empty());
        assert!(env.is_empty());

        // Within the count bound, values are held only up to the first
        // malformed entry, and never beyond the transport's own limits.
        let mut env: Vec<_> = (0..REQ_MAX_CHUNKS)
            .map(|i| (format!("{REQ_ENV_PREFIX}{i}"), "x".repeat(REQ_CHUNK_BYTES)))
            .collect();
        let scrubbed = scrub_request_chunks(&mut env);
        assert_eq!(scrubbed.error, None);
        assert_eq!(scrubbed.chunks.len(), REQ_MAX_CHUNKS);
        assert!(
            scrubbed
                .chunks
                .iter()
                .all(|(_, value)| value.len() <= REQ_CHUNK_BYTES)
        );
    }

    #[test]
    fn request_env_limit_errors_keep_their_precedence_and_still_scrub() {
        // Too many entries wins over a malformed one among them.
        let mut env: Vec<_> = (0..=REQ_MAX_CHUNKS)
            .map(|i| (format!("{REQ_ENV_PREFIX}{i}"), "x".to_owned()))
            .collect();
        env[1].0 = format!("{REQ_ENV_PREFIX}bogus");
        env.push(("KEEP".to_owned(), "value".to_owned()));
        assert_eq!(
            decode_request_env(&mut env),
            Err(ProtoError::RequestTooLarge)
        );
        assert_eq!(env, [("KEEP".to_owned(), "value".to_owned())]);

        // Otherwise the first malformed entry in environment order is reported.
        let mut env = vec![
            (
                format!("{REQ_ENV_PREFIX}7"),
                "x".repeat(REQ_CHUNK_BYTES + 1),
            ),
            (format!("{REQ_ENV_PREFIX}bogus"), "x".to_owned()),
            ("KEEP".to_owned(), "value".to_owned()),
        ];
        assert_eq!(
            decode_request_env(&mut env),
            Err(ProtoError::ChunkTooLarge(7))
        );
        assert_eq!(env, [("KEEP".to_owned(), "value".to_owned())]);
    }

    #[test]
    fn request_env_scrubs_private_values_before_failing() {
        let mut env = vec![
            ("KEEP".to_owned(), "value".to_owned()),
            (format!("{REQ_ENV_PREFIX}0"), "not json".to_owned()),
            (format!("{REQ_ENV_PREFIX}bogus"), "secret".to_owned()),
        ];
        assert_eq!(
            decode_request_env(&mut env),
            Err(ProtoError::InvalidChunkKey)
        );
        assert_eq!(env, [("KEEP".to_owned(), "value".to_owned())]);
        assert!(!ProtoError::InvalidChunkKey.to_string().contains("secret"));
    }

    #[test]
    fn request_env_rejects_signed_chunk_index() {
        let mut env = encode_request_env(&fixture()).unwrap();
        assert_eq!(env.len(), 1);
        env[0].0 = format!("{REQ_ENV_PREFIX}+0");
        assert_eq!(
            decode_request_env(&mut env),
            Err(ProtoError::InvalidChunkKey)
        );
        assert!(env.is_empty());
    }

    #[test]
    fn nested_unknown_fields_fail_closed() {
        for path in [
            &["job"][..],
            &["job", "ui"],
            &["mxc"],
            &["mxc", "fs"],
            &["mxc", "net"],
        ] {
            let mut value = serde_json::to_value(fixture()).unwrap();
            let mut node = &mut value;
            for key in path {
                node = node.get_mut(*key).unwrap();
            }
            node.as_object_mut()
                .unwrap()
                .insert("added_later".to_owned(), true.into());
            let mut env = chunk_json(&serde_json::to_string(&value).unwrap());
            assert_eq!(
                decode_request_env(&mut env),
                Err(ProtoError::InvalidJson),
                "unknown field under {path:?} must be refused"
            );
        }
    }

    #[test]
    fn request_env_rejects_an_oversized_request() {
        let mut request = fixture();
        request.env = vec![("BIG".to_owned(), "x".repeat(REQ_MAX_BYTES))];
        assert_eq!(
            encode_request_env(&request),
            Err(ProtoError::RequestTooLarge)
        );
    }

    #[test]
    fn version_field_required() {
        let mut value = serde_json::to_value(fixture()).unwrap();
        assert!(value.as_object_mut().unwrap().remove("version").is_some());
        let json = serde_json::to_string(&value).unwrap();
        let mut env = chunk_json(&json);
        assert_eq!(decode_request_env(&mut env), Err(ProtoError::InvalidJson));
        assert!(env.is_empty());
    }

    #[test]
    fn newer_version_with_new_fields_reports_the_version() {
        let mut value = serde_json::to_value(fixture()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.insert("version".into(), (WIN_PROTO_VERSION + 1).into());
        object.insert("added_in_v2".into(), true.into());
        let json = serde_json::to_string(&value).unwrap();
        let mut env = chunk_json(&json);
        assert_eq!(
            decode_request_env(&mut env),
            Err(ProtoError::UnsupportedVersion(WIN_PROTO_VERSION + 1))
        );
    }

    #[test]
    fn unsupported_version_is_rejected_without_echoing_the_request() {
        let mut request = fixture();
        request.version = WIN_PROTO_VERSION + 1;
        let mut env = encode_request_env(&request).unwrap();
        let error = decode_request_env(&mut env).unwrap_err();
        assert_eq!(error, ProtoError::UnsupportedVersion(WIN_PROTO_VERSION + 1));
        assert!(!error.to_string().contains("profile-a"));
        assert!(env.is_empty());
    }

    #[test]
    fn request_rejects_unknown_fields() {
        let mut value = serde_json::to_value(fixture()).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("unexpected".to_owned(), serde_json::Value::Bool(true));
        let json = serde_json::to_string(&value).unwrap();
        let mut env = chunk_json(&json);
        assert_eq!(decode_request_env(&mut env), Err(ProtoError::InvalidJson));
        assert!(env.is_empty());
    }

    #[test]
    fn request_rejects_mxc_policy_mode_mismatches() {
        let mut mxc_without_policy = serde_json::to_value(fixture()).unwrap();
        mxc_without_policy["mxc"] = serde_json::Value::Null;

        let mut mxc_with_missing_policy = serde_json::to_value(fixture()).unwrap();
        mxc_with_missing_policy
            .as_object_mut()
            .unwrap()
            .remove("mxc");

        let mut job_with_policy = serde_json::to_value(fixture()).unwrap();
        job_with_policy["mode"] = serde_json::json!("job");

        for value in [mxc_without_policy, mxc_with_missing_policy, job_with_policy] {
            let json = serde_json::to_string(&value).unwrap();
            let mut env = chunk_json(&json);
            assert_eq!(
                decode_request_env(&mut env),
                Err(ProtoError::InvalidRequest)
            );
            assert!(env.is_empty());
        }
    }

    #[test]
    fn request_rejects_cpu_rates_outside_the_documented_range() {
        for cpu_rate in [0, 65_535] {
            let mut value = serde_json::to_value(fixture()).unwrap();
            value["job"]["cpu_rate"] = serde_json::json!(cpu_rate);
            let json = serde_json::to_string(&value).unwrap();
            let mut env = chunk_json(&json);
            assert_eq!(
                decode_request_env(&mut env),
                Err(ProtoError::InvalidRequest)
            );
            assert!(env.is_empty());
        }
    }

    #[test]
    fn request_accepts_cpu_rates_at_the_documented_boundaries() {
        for cpu_rate in [1, 10_000] {
            let mut request = fixture();
            request.job.cpu_rate = Some(cpu_rate);
            let mut env = encode_request_env(&request).unwrap();
            assert_eq!(decode_request_env(&mut env), Ok(request));
        }
    }

    #[test]
    fn request_rejects_nul_control_and_invalid_env_names() {
        let mut bad = Vec::new();
        let mut request = fixture();
        request.cwd = "C:\\work\0hidden".to_owned();
        bad.push(request);
        let mut request = fixture();
        request.argv.push("arg\0injected".to_owned());
        bad.push(request);
        let mut request = fixture();
        request.env = vec![("A".to_owned(), "value\0x".to_owned())];
        bad.push(request);
        let mut request = fixture();
        request.env = vec![("A=B".to_owned(), "value".to_owned())];
        bad.push(request);
        let mut request = fixture();
        request.env = vec![(String::new(), "value".to_owned())];
        bad.push(request);
        let mut request = fixture();
        request.env = vec![("A\nB".to_owned(), "value".to_owned())];
        bad.push(request);
        let mut request = fixture();
        request.status_path = Some("C:\\work\\status\n".to_owned());
        bad.push(request);
        let mut request = fixture();
        request.mxc.as_mut().unwrap().net = WinNetPolicy::ProxyOnly {
            proxy_url: "http://127.0.0.1:1234\r\nX-Evil: 1".to_owned(),
            peer: None,
        };
        bad.push(request);

        for request in bad {
            let mut env = encode_request_env(&request).unwrap();
            assert_eq!(
                decode_request_env(&mut env),
                Err(ProtoError::InvalidRequest)
            );
            assert!(env.is_empty());
        }
    }

    #[test]
    fn request_rejects_relative_and_control_paths() {
        let mut bad = Vec::new();
        let mut request = fixture();
        request.cwd = "work".to_owned();
        bad.push(request);
        let mut request = fixture();
        request.argv = vec!["app.exe".to_owned()];
        bad.push(request);
        let mut request = fixture();
        request
            .mxc
            .as_mut()
            .unwrap()
            .fs
            .read_only
            .push("..\\outside".to_owned());
        bad.push(request);
        let mut request = fixture();
        request
            .mxc
            .as_mut()
            .unwrap()
            .fs
            .deny
            .push("C:\\work\ninjected".to_owned());
        bad.push(request);

        for request in bad {
            let mut env = encode_request_env(&request).unwrap();
            assert_eq!(
                decode_request_env(&mut env),
                Err(ProtoError::InvalidRequest)
            );
            assert!(env.is_empty());
        }

        assert!(valid_absolute_path(r"C:\work"));
        assert!(valid_absolute_path("C:/work"));
        assert!(valid_absolute_path(r"\\server\share"));
        assert!(!valid_absolute_path("C:relative"));
        assert!(!valid_absolute_path(r"\rooted"));
    }

    #[test]
    fn validate_rejects_wrong_version() {
        let mut request = fixture();
        request.version = WIN_PROTO_VERSION + 1;
        assert_eq!(
            request.validate(),
            Err(ProtoError::UnsupportedVersion(WIN_PROTO_VERSION + 1))
        );
    }

    #[test]
    fn request_rejects_unknown_fields_on_none_network_policy() {
        let mut value = serde_json::to_value(fixture()).unwrap();
        value["mxc"]["net"] = serde_json::json!({
            "kind": "none",
            "deny": ["10.0.0.0/8"],
        });
        let mut env = chunk_json(&serde_json::to_string(&value).unwrap());
        assert_eq!(decode_request_env(&mut env), Err(ProtoError::InvalidJson));
    }

    #[test]
    fn request_rejects_unknown_fields_on_open_network_policy() {
        let mut value = serde_json::to_value(fixture()).unwrap();
        value["mxc"]["net"] = serde_json::json!({
            "kind": "open",
            "deny": ["10.0.0.0/8"],
        });
        let mut env = chunk_json(&serde_json::to_string(&value).unwrap());
        assert_eq!(decode_request_env(&mut env), Err(ProtoError::InvalidJson));
    }

    #[test]
    fn wire_names_are_lowercase_for_modes_and_stdio() {
        assert_eq!(serde_json::to_string(&WinMode::Mxc).unwrap(), "\"mxc\"");
        assert_eq!(serde_json::to_string(&WinMode::Job).unwrap(), "\"job\"");
        assert_eq!(
            serde_json::to_string(&WinStdio::Pipes).unwrap(),
            "\"pipes\""
        );
        assert_eq!(
            serde_json::to_string(&WinStdio::Console).unwrap(),
            "\"console\""
        );
    }

    #[test]
    fn winnet_policy_rejects_duplicate_fields() {
        for json in [
            r#"{"kind":"none","kind":"open"}"#,
            r#"{"kind":"proxy-only","proxy_url":"a","proxy_url":"b"}"#,
            r#"{"kind":"outbound","deny":[],"deny":["10.0.0.0/8"],"host_loopback":false}"#,
        ] {
            assert!(
                serde_json::from_str::<WinNetPolicy>(json).is_err(),
                "duplicate field must be refused: {json}"
            );
        }
    }

    #[test]
    fn winnet_policy_serde_shapes() {
        let cases = [
            (WinNetPolicy::None, serde_json::json!({ "kind": "none" })),
            (WinNetPolicy::Open, serde_json::json!({ "kind": "open" })),
            (
                WinNetPolicy::Outbound {
                    deny: vec!["10.0.0.0/8".to_owned()],
                    host_loopback: false,
                },
                serde_json::json!({
                    "kind": "outbound",
                    "deny": ["10.0.0.0/8"],
                    "host_loopback": false,
                }),
            ),
            (
                WinNetPolicy::ProxyOnly {
                    proxy_url: "http://127.0.0.1:9".to_owned(),
                    peer: Some("profile-a".to_owned()),
                },
                serde_json::json!({
                    "kind": "proxy-only",
                    "proxy_url": "http://127.0.0.1:9",
                    "peer": "profile-a",
                }),
            ),
        ];
        for (policy, shape) in cases {
            assert_eq!(serde_json::to_value(&policy).unwrap(), shape);
            assert_eq!(
                serde_json::from_value::<WinNetPolicy>(shape).unwrap(),
                policy
            );
        }
    }

    #[test]
    fn status_and_probe_round_trip() {
        let status = HelperStatus {
            version: WIN_PROTO_VERSION,
            mode: WinMode::Job,
            child_pid: 4242,
            applied: WinJobLimits {
                cpu_rate: Some(5_000),
                job_commit_bytes: Some(1 << 30),
                active_processes: Some(8),
                ui: WinUiRestrictions {
                    read_clipboard: false,
                    ..WinUiRestrictions::default()
                },
            },
            degraded: vec!["job-wait-timeout".to_owned()],
            peer: Some(PeerIdentity {
                profile: "profile-a".to_owned(),
                sid: "S-1-15-2-1".to_owned(),
            }),
        };
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(serde_json::from_str::<HelperStatus>(&json).unwrap(), status);

        let mut status_value = serde_json::to_value(&status).unwrap();
        status_value["applied"]
            .as_object_mut()
            .unwrap()
            .insert("new_limit".to_owned(), true.into());
        status_value["applied"]["ui"]
            .as_object_mut()
            .unwrap()
            .insert("new_ui_limit".to_owned(), true.into());
        assert_eq!(
            serde_json::from_value::<HelperStatus>(status_value).unwrap(),
            status
        );

        let probe = WinProbeReport {
            version: WIN_PROTO_VERSION,
            os: WinOsVersion {
                major: 10,
                minor: 0,
                build: 26_100,
                ubr: 1,
                server: false,
                edition: "Windows 11 Pro".to_owned(),
            },
            job_objects: true,
            cpu_rate_nested: None,
            local_volumes: vec![r"C:\".to_owned()],
            psec: PsecSupport {
                exports: true,
                schema_1_0: true,
                schema_1_1: true,
                create_close_ok: true,
                fs_deny: true,
                identityless_loopback_proxy: true,
                proxy_peer: true,
                error: None,
            },
        };
        let json = serde_json::to_string(&probe).unwrap();
        assert_eq!(
            serde_json::from_str::<WinProbeReport>(&json).unwrap(),
            probe
        );
    }
}
