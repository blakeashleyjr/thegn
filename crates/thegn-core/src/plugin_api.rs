//! The Plugin API Contract (v0)
//!
//! This module defines the transport-agnostic vocabulary of the thegn plugin
//! API. These types are the serialization layer between the host and any plugin
//! mechanism (WASM, subprocess, Rhai).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Display;

/// Semantic version of the API contract itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct ApiVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

// The wire representation is a string; the unchanged Deserialize implementation
// owns the three-u32 grammar. Deriving from the Rust fields describes an object.
impl schemars::JsonSchema for ApiVersion {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ApiVersion".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <String as schemars::JsonSchema>::json_schema(generator)
    }
}

/// Current Plugin API contract version implemented by this crate.
///
/// v0.6 (additive over v0.5): [`RowUpdate`] gains the optional transient-value fields
/// `ttl_secs` (dropped after 1..=86400 seconds) and `until_scan` (dropped on the worktree's
/// next changed [`WORKTREE_SCANNED_EVENT`]). A v0.5 manifest negotiates unchanged; a plugin
/// that uses the fields declares 0.6.0 so an older host refuses it instead of keeping the
/// value forever.
///
/// v0.5 (additive over v0.4): the [`ExtensionPoint::WorktreeField`] extension point with
/// resident row-field producers. A v0.4 manifest negotiates unchanged.
///
/// v0.4 (additive over v0.3): the [`ExtensionPoint::AppTab`] extension point with the
/// [`crate::plugin_app`] AppView/AppEvent widget contract, and the [`PluginSpec::background`]
/// permission for `background:sync`. A v0.3 manifest negotiates unchanged.
///
/// v0.3 (additive over v0.2): [`View`] gains optional multi-row `rows`, [`Span`]
/// gains an optional theme-slot `slot` (with [`StyleRole`] as the fallback), and
/// [`ExtensionPoint::PanelSection`] joins the vocabulary. Every addition
/// defaults, so a v0.2 plugin and an older host keep working (the negotiation in
/// [`HostContract::negotiate`] accepts a lower-or-equal minor).
///
/// 0.2 → 0.3: additive — the control `Scope` lattice gained `exec` (the
/// `[[presets]]` launch capability), which widens the scope enum the plugin
/// manifest projects. Older plugins keep negotiating; nothing was removed.
pub const API_VERSION: ApiVersion = ApiVersion {
    major: 0,
    minor: 6,
    patch: 0,
};

/// Host-originated `on_event` kind sent when a worktree's git glyph scan lands with a
/// changed result. Payload: `{"path": <worktree path>, "branch": <branch or null>}`.
pub const WORKTREE_SCANNED_EVENT: &str = "thegn.worktree_scanned";

/// Largest accepted [`RowUpdate::ttl_secs`] (one day). `0` is rejected too, so a zero can
/// never be read as "never expires".
pub const MAX_ROW_TTL_SECS: u32 = 86_400;

impl std::fmt::Display for ApiVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl ApiVersion {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl<'de> Deserialize<'de> for ApiVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        let mut parts = s.split('.');
        let parse_part = |part: Option<&str>| {
            part.and_then(|value| value.parse::<u32>().ok())
                .ok_or_else(|| {
                    <D::Error as serde::de::Error>::custom(
                        "plugin API version must be major.minor.patch with numeric components",
                    )
                })
        };
        let major = parse_part(parts.next())?;
        let minor = parse_part(parts.next())?;
        let patch = parse_part(parts.next())?;
        if parts.next().is_some() {
            return Err(<D::Error as serde::de::Error>::custom(
                "plugin API version must contain exactly three numeric components",
            ));
        }
        Ok(Self::new(major, minor, patch))
    }
}

impl Serialize for ApiVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{}.{}.{}", self.major, self.minor, self.patch))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct PluginId(String);

impl PluginId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct ContributionId(String);

impl ContributionId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(transparent)]
pub struct SurfaceId(String);

impl SurfaceId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A capability grant or request (`kind:target`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct Capability(String);

impl Capability {
    pub fn parse(s: &str) -> Option<Self> {
        let (kind, target) = s.split_once(':')?;
        (!kind.is_empty() && !target.is_empty() && !s.chars().any(char::is_control))
            .then(|| Self(s.to_string()))
    }

    pub fn new(kind: impl AsRef<str>, target: impl AsRef<str>) -> Self {
        Self(format!("{}:{}", kind.as_ref(), target.as_ref()))
    }

    pub fn kind(&self) -> &str {
        self.0.split_once(':').map(|(kind, _)| kind).unwrap_or("")
    }

    pub fn target(&self) -> &str {
        self.0
            .split_once(':')
            .map(|(_, target)| target)
            .unwrap_or("")
    }

    /// The whole `"kind:target"` string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn surface_capability_for(ep: &ExtensionPoint) -> Option<Capability> {
    let scope = match ep {
        ExtensionPoint::AppTab => "app",
        ExtensionPoint::WorktreeField => "rowfield",
        ExtensionPoint::StatusBarSegment => "statusbar",
        ExtensionPoint::PanelSection => "panel",
        ExtensionPoint::SidebarTab => "sidebar",
        ExtensionPoint::PaletteAction => "palette",
        ExtensionPoint::NotificationSource => "notification",
        ExtensionPoint::IssueProvider
        | ExtensionPoint::CiProvider
        | ExtensionPoint::ForgeProvider => "provider",
        ExtensionPoint::DebugAdapter => "debug",
        ExtensionPoint::HarnessAdapter => "harness",
        ExtensionPoint::ProgramAdapter => "program",
        ExtensionPoint::Theme => "theme",
        ExtensionPoint::Automation => "automation",
        ExtensionPoint::DataSource => "data",
        ExtensionPoint::Unknown(_) => return None,
    };
    Some(Capability::new("surface", scope))
}

/// The typed slots the host offers for plugins to fill.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
pub enum ExtensionPoint {
    /// A resident producer of one sidebar worktree field (API 0.5).
    WorktreeField,
    /// Resident application tab rendered from an [`crate::plugin_app::AppView`] (API 0.4).
    AppTab,
    StatusBarSegment,
    /// Reserved v0.3 vocabulary for a plugin-contributed accordion section in
    /// the info panel. The wire shape and cached [`View`] model are stable, but
    /// current hosts negotiate this point as unsupported until host-side
    /// accordion placement and row activation land.
    PanelSection,
    SidebarTab,
    PaletteAction,
    NotificationSource,
    HarnessAdapter,
    ProgramAdapter,
    Theme,
    Automation,
    DataSource,
    /// The plugin IS an issue-tracker backend: the host bridges the issue
    /// seam's operations to it as `provider.call` requests (`seam:
    /// "issues"`). The contribution's `caps` may carry provider facts; its
    /// `label` is the account name shown in the panel.
    IssueProvider,
    /// Reserved vocabulary: a plugin-backed CI provider. Accepted by the
    /// wire, negotiated unsupported by the host until CI selection can name
    /// plugin providers.
    CiProvider,
    /// Reserved vocabulary: a plugin-backed forge. Same status as
    /// [`ExtensionPoint::CiProvider`].
    ForgeProvider,
    /// Reserved vocabulary: a plugin-backed debugger adapter (DAP) provider.
    /// Accepted by the wire, negotiated unsupported until the host's debug
    /// seam can bridge plugin adapters.
    DebugAdapter,
    #[serde(untagged)]
    Unknown(String),
}

impl ExtensionPoint {
    /// Stable wire spelling used by contract inspection and diagnostics.
    pub fn wire_name(&self) -> &str {
        match self {
            Self::WorktreeField => "WorktreeField",
            Self::AppTab => "AppTab",
            Self::StatusBarSegment => "StatusBarSegment",
            Self::PanelSection => "PanelSection",
            Self::SidebarTab => "SidebarTab",
            Self::PaletteAction => "PaletteAction",
            Self::NotificationSource => "NotificationSource",
            Self::HarnessAdapter => "HarnessAdapter",
            Self::ProgramAdapter => "ProgramAdapter",
            Self::Theme => "Theme",
            Self::Automation => "Automation",
            Self::DataSource => "DataSource",
            Self::IssueProvider => "IssueProvider",
            Self::CiProvider => "CiProvider",
            Self::ForgeProvider => "ForgeProvider",
            Self::DebugAdapter => "DebugAdapter",
            Self::Unknown(name) => name,
        }
    }
}

/// The visual role a plugin may assign to a worktree row field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub enum RowRole {
    Accent,
    Dim,
    Good,
    Warn,
    Bad,
    Unknown,
}

impl<'de> Deserialize<'de> for RowRole {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "Accent" => Self::Accent,
            "Dim" => Self::Dim,
            "Good" => Self::Good,
            "Warn" => Self::Warn,
            "Bad" => Self::Bad,
            _ => Self::Unknown,
        })
    }
}

/// One row-field value carried by an `update` notification.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct RowUpdate {
    pub worktree: String,
    pub text: String,
    pub role: RowRole,
    /// API 0.6: drop the value this many seconds after the host admitted it
    /// (`1..=MAX_ROW_TTL_SECS`). Absent: the value persists until replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u32>,
    /// API 0.6: drop the value on this worktree's next changed
    /// [`WORKTREE_SCANNED_EVENT`], whether or not the plugin subscribed to it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub until_scan: bool,
}

/// The manifest capability payload for a `WorktreeField` contribution.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct WorktreeFieldCaps {
    pub field: String,
    #[serde(default)]
    pub slot: RowFieldSlot,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum RowFieldSlot {
    #[default]
    Detail,
    Badge,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CadenceHint {
    OnDemand,
    Interval { millis: u64 },
    OnEvent { events: Vec<String> },
}

impl CadenceHint {
    pub fn kind(&self) -> CadenceKind {
        match self {
            Self::OnDemand => CadenceKind::OnDemand,
            Self::Interval { .. } => CadenceKind::Interval,
            Self::OnEvent { .. } => CadenceKind::OnEvent,
        }
    }
}

/// A plugin's request to claim a single ExtensionPoint instance.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Contribution {
    pub id: ContributionId,
    pub extension_point: ExtensionPoint,
    pub label: String,
    pub surface: Option<SurfaceId>,
    #[serde(default = "default_on_demand")]
    pub cadence: CadenceHint,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    /// Provider contributions (CI / issue / forge) declare the seam's caps
    /// struct here; the host deserializes it into the seam's `XCaps` at load
    /// (missing keys ⇒ `false`, least privilege). `Null` for non-providers.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub caps: serde_json::Value,
    /// `PaletteAction` contributions may ask for a default chord (the user's
    /// `[keybinds]` still wins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chord: Option<String>,
}

fn default_on_demand() -> CadenceHint {
    CadenceHint::OnDemand
}

/// The plugin's identity and its full capability/contribution declaration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PluginManifest {
    pub id: PluginId,
    pub name: String,
    pub version: String,
    pub api: ApiVersion,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub contributions: Vec<Contribution>,
}

/// How the host runs a plugin process.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PluginMode {
    /// Spawn per poll/render, read NDJSON to exit (the calendar `command`
    /// source's shape). Stdin is closed.
    #[default]
    OneShot,
    /// One long-lived process driven over stdin/stdout for the session.
    Resident,
}

impl PluginMode {
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::OneShot => "one_shot",
            Self::Resident => "resident",
        }
    }
}

fn default_timeout_secs() -> u64 {
    30
}

/// Maximum admitted wall-clock duration for one plugin run.
pub const MAX_PLUGIN_TIMEOUT_SECS: u64 = 3600;

fn default_true() -> bool {
    true
}

/// Everything needed to *run* a plugin: the manifest says what it is, the
/// spec says how to start it. This is the `[[plugins]]` config shape (and a
/// `plugin.toml` in a plugin directory); every field beyond the manifest has
/// a default, so a v0.1 manifest plus `command` is a valid v0.2 spec.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct PluginSpec {
    #[serde(flatten)]
    pub manifest: PluginManifest,
    /// argv — never a shell string, so arguments with spaces survive and no
    /// shell is involved in launching plugin code.
    pub command: Vec<String>,
    /// Working directory; empty = the plugin's own directory (or the host cwd
    /// for config-declared plugins).
    #[serde(default)]
    pub cwd: String,
    /// Optional child environment. Plain values pass through verbatim;
    /// `keyring:`, `env:`, and `file:` references resolve at spawn for
    /// config-declared `[[plugins]]` entries through the host secret broker.
    /// An unresolved reference refuses the plugin, and references in a
    /// directory `plugin.toml` are refused without expansion.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Per-call (one-shot: per-run) wall-clock cap before the process group
    /// is killed, clamped to [`MAX_PLUGIN_TIMEOUT_SECS`] seconds.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Host-capability scopes this plugin holds for `host.call` — the same
    /// lattice as control-API tokens (`read` / `write` / `git` / `merge_add` /
    /// `exec` / `admin`). Write, Git, and Exec are independent; Admin implies
    /// all of them. Plugin `merge.add` is currently refused because the daemon
    /// cannot bind the plugin session to its canonical worktree and branch.
    #[serde(default, deserialize_with = "deserialize_plugin_scopes")]
    pub scopes: Vec<crate::control::Scope>,
    #[serde(default)]
    pub mode: PluginMode,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// User permission for declared `background:sync` work while the plugin's
    /// app tab is hidden. Effective only for resident plugins that declare the
    /// capability; declaring it still requires `trusted_native`.
    #[serde(default)]
    pub background: bool,
    /// Explicitly opts this plugin into running as unsandboxed native code
    /// with the user's full authority. Declared capabilities and scopes are
    /// protocol checks, not executable containment.
    #[serde(default)]
    pub trusted_native: bool,
}

/// Whether a native plugin has the explicit trust required by its grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeTrust {
    Ungated,
    Trusted,
    Refused { gated_by: Vec<String> },
}

/// A manifest is user-authored, so a scope it names that this build does not
/// know is an error, not a silently empty grant. (On the wire `Scope` decodes
/// an unknown value to `Scope::Unknown`, which grants nothing; that tolerance
/// is for a newer daemon's reply, not for a typo in a plugin's `scopes`.)
fn deserialize_plugin_scopes<'de, D>(
    deserializer: D,
) -> Result<Vec<crate::control::Scope>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let scopes = Vec::<crate::control::Scope>::deserialize(deserializer)?;
    if scopes.contains(&crate::control::Scope::Unknown) {
        return Err(serde::de::Error::custom(
            "unknown scope (expected read, write, git, merge_add, exec or admin)",
        ));
    }
    Ok(scopes)
}

impl PluginSpec {
    /// The admitted wall-clock limit for one plugin run.
    pub fn run_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.timeout_secs.clamp(1, MAX_PLUGIN_TIMEOUT_SECS))
    }

    /// The scope set a `host.call` is checked against.
    pub fn scope_set(&self) -> crate::control::ScopeSet {
        crate::control::ScopeSet::of(&self.scopes)
    }

    /// Protocol grants that make native execution require explicit trust.
    pub fn gated_by(&self) -> Vec<String> {
        let mut gated = self
            .manifest
            .capabilities
            .iter()
            .filter(|capability| capability.kind() != "surface")
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        gated.sort();
        if !self.scopes.is_empty() {
            gated.push(format!("scopes:{}", self.scope_set().to_csv()));
        }
        gated
    }

    /// Classify whether this plugin may run as native code under its grants.
    pub fn native_trust(&self) -> NativeTrust {
        let gated_by = self.gated_by();
        if gated_by.is_empty() {
            NativeTrust::Ungated
        } else if self.trusted_native {
            NativeTrust::Trusted
        } else {
            NativeTrust::Refused { gated_by }
        }
    }
}

impl NativeTrust {
    /// Stable machine-readable label shared by plugin inspection surfaces.
    pub fn status_token(&self) -> &'static str {
        match self {
            Self::Ungated => "ungated",
            Self::Trusted => "trusted-native",
            Self::Refused { .. } => "refused-untrusted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginApiError {
    IncompatibleApi {
        required: ApiVersion,
        got: ApiVersion,
    },
    CapabilityDenied {
        capability: Capability,
        operation: String,
    },
    UnsupportedExtensionPoint(String),
    UnknownExtensionPoint(String),
    UndeclaredContribution(String),
    ContributionTypeMismatch {
        id: String,
        declared: String,
        registered: String,
    },
    ContributionChanged(String),
    UnsupportedIo(String),
    QuotaExceeded {
        what: &'static str,
        size: usize,
        limit: usize,
    },
}

impl Display for PluginApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncompatibleApi { required, got } => {
                write!(f, "incompatible api: host {required:?}, plugin {got:?}")
            }
            Self::CapabilityDenied {
                capability,
                operation,
            } => {
                write!(
                    f,
                    "denied: capability {:?} required for {}",
                    capability.0, operation
                )
            }
            Self::UnsupportedExtensionPoint(s) => {
                write!(f, "unsupported extension point: {s}")
            }
            Self::UnknownExtensionPoint(s) => write!(f, "unknown extension point: {s}"),
            Self::UndeclaredContribution(id) => {
                write!(f, "contribution was not negotiated: {id}")
            }
            Self::ContributionTypeMismatch {
                id,
                declared,
                registered,
            } => write!(
                f,
                "contribution {id} registered as {registered}, negotiated as {declared}"
            ),
            Self::ContributionChanged(id) => {
                write!(
                    f,
                    "registered contribution differs from negotiated declaration: {id}"
                )
            }
            Self::UnsupportedIo(scheme) => write!(f, "I/O scheme is unsupported: {scheme}"),
            Self::QuotaExceeded { what, size, limit } => {
                write!(f, "plugin quota exceeded: {what} ({size} > {limit})")
            }
        }
    }
}

impl std::error::Error for PluginApiError {}

/// A negotiated load session: the host's answer to the manifest.
#[derive(Debug, Clone, Default)]
pub struct NegotiatedManifest {
    pub api: ApiVersion,
    pub granted: std::collections::HashSet<Capability>,
    pub denied: std::collections::HashSet<Capability>,
    pub accepted_contributions: Vec<Contribution>,
    /// Compatibility projection retained for callers that only distinguish
    /// accepted from unsupported contributions. New inspection surfaces use
    /// [`NegotiatedManifest::rejected_contributions`] for stable reasons.
    pub unsupported_contributions: Vec<Contribution>,
    pub rejected_contributions: Vec<ContributionRejection>,
    /// Every point this host contract will permit for runtime `register`.
    pub supported_extension_points: std::collections::HashSet<ExtensionPoint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionRejection {
    pub contribution: Contribution,
    /// Machine-checkable class of [`ContributionRejection::reason`].
    pub kind: RejectionKind,
    pub reason: String,
}

/// Why negotiation refused a contribution, as a typed class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionKind {
    /// The host does not run this extension point. `state` is its support row
    /// state, or `None` when the point is absent from the host contract.
    Unsupported { state: Option<SupportState> },
    /// The point was introduced after the manifest's declared API version.
    RequiresNewerApi,
    /// The manifest omits the point's required surface capability.
    MissingCapability,
    /// The point needs a `surface` and the contribution has none.
    MissingSurface,
    /// The spec's run mode or cadence is outside the point's support row.
    ModeOrCadence,
    /// A contribution id, surface, or single-instance slot is already taken.
    Duplicate,
}

impl RejectionKind {
    pub const fn is_unsupported(self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }
}

impl NegotiatedManifest {
    pub fn is_capability_granted(&self, cap: &Capability) -> bool {
        self.granted.contains(cap)
    }

    pub fn is_capability_denied(&self, cap: &Capability) -> bool {
        self.denied.contains(cap)
    }
}

pub struct HostContract {
    pub api_version: ApiVersion,
    pub available_extension_points: std::collections::HashSet<ExtensionPoint>,
    pub granted_capabilities: std::collections::HashSet<Capability>,
    extension_support: Vec<ExtensionPointSupport>,
}

impl HostContract {
    pub fn new(api: ApiVersion) -> Self {
        Self {
            api_version: api,
            available_extension_points: Default::default(),
            granted_capabilities: Default::default(),
            extension_support: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_extension_points(mut self, eps: impl IntoIterator<Item = ExtensionPoint>) -> Self {
        self.available_extension_points.extend(eps);
        self
    }

    /// Install the complete support table for one host build. Only `wired`
    /// rows become negotiable; reserved and separately-owned vocabulary stays
    /// inspectable without accidentally becoming runtime support.
    #[must_use]
    pub fn with_extension_support(
        mut self,
        rows: impl IntoIterator<Item = ExtensionPointSupport>,
    ) -> Self {
        self.extension_support.extend(rows);
        self.available_extension_points.extend(
            self.extension_support
                .iter()
                .filter(|row| row.state == SupportState::Wired)
                .map(|row| row.extension_point.clone()),
        );
        self
    }

    #[must_use]
    pub fn with_grants(mut self, caps: impl IntoIterator<Item = Capability>) -> Self {
        self.granted_capabilities.extend(caps);
        self
    }

    pub fn extension_support(&self) -> &[ExtensionPointSupport] {
        &self.extension_support
    }

    pub fn support_for(&self, point: &ExtensionPoint) -> Option<&ExtensionPointSupport> {
        self.extension_support
            .iter()
            .find(|row| &row.extension_point == point)
    }

    pub fn negotiate(
        &self,
        manifest: &PluginManifest,
    ) -> Result<NegotiatedManifest, PluginApiError> {
        self.negotiate_in_mode(manifest, None)
    }

    /// Mode and cadence are checked before the duplicate checks, so a
    /// contribution refused for its mode or cadence never claims an id,
    /// surface, or the issue-provider slot from a later valid one.
    fn negotiate_in_mode(
        &self,
        manifest: &PluginManifest,
        mode: Option<PluginMode>,
    ) -> Result<NegotiatedManifest, PluginApiError> {
        validate_manifest_bounds(manifest)?;
        if manifest.api.major != self.api_version.major
            || manifest.api.minor > self.api_version.minor
        {
            return Err(PluginApiError::IncompatibleApi {
                required: self.api_version,
                got: manifest.api,
            });
        }

        let mut neg = NegotiatedManifest {
            api: manifest.api,
            supported_extension_points: self.available_extension_points.clone(),
            ..Default::default()
        };

        for cap in &manifest.capabilities {
            if self.granted_capabilities.contains(cap) {
                neg.granted.insert(cap.clone());
            } else {
                neg.denied.insert(cap.clone());
            }
        }

        let mut accepted_ids = HashSet::new();
        let mut accepted_surfaces: HashSet<String> = HashSet::new();
        let mut accepted_issue_provider: Option<String> = None;
        for contrib in &manifest.contributions {
            let support = self.support_for(&contrib.extension_point);
            let rejection = if !self
                .available_extension_points
                .contains(&contrib.extension_point)
            {
                let reason = support
                    .map(ExtensionPointSupport::unavailable_reason)
                    .unwrap_or_else(|| {
                        format!(
                            "unsupported extension point {}: not present in this host contract",
                            contrib.extension_point.wire_name()
                        )
                    });
                Some((
                    RejectionKind::Unsupported {
                        state: support.map(|row| row.state),
                    },
                    reason,
                ))
            } else if support.is_some_and(|row| row.since > manifest.api) {
                Some((
                    RejectionKind::RequiresNewerApi,
                    format!(
                        "extension point {} requires API {}; manifest declares {}",
                        contrib.extension_point.wire_name(),
                        support.expect("checked support row").since,
                        manifest.api
                    ),
                ))
            } else if let Some(required) = support.and_then(|row| row.required_capability)
                && !manifest
                    .capabilities
                    .iter()
                    .any(|cap| cap.as_str() == required)
            {
                Some((
                    RejectionKind::MissingCapability,
                    format!(
                        "extension point {} requires declared capability {required}",
                        contrib.extension_point.wire_name()
                    ),
                ))
            } else if matches!(
                contrib.extension_point,
                ExtensionPoint::AppTab | ExtensionPoint::WorktreeField
            ) && contrib.surface.is_none()
            {
                Some((
                    RejectionKind::MissingSurface,
                    format!(
                        "extension point {} requires a surface",
                        contrib.extension_point.wire_name()
                    ),
                ))
            } else if let Some(reason) = mode.and_then(|mode| {
                support.and_then(|row| mode_or_cadence_rejection(row, contrib, mode))
            }) {
                Some((RejectionKind::ModeOrCadence, reason))
            } else if accepted_ids.contains(contrib.id.as_str()) {
                Some((
                    RejectionKind::Duplicate,
                    format!("duplicate contribution id {}", contrib.id.as_str()),
                ))
            } else if let Some(surface) = &contrib.surface
                && accepted_surfaces.contains(surface.as_str())
            {
                Some((
                    RejectionKind::Duplicate,
                    format!(
                        "duplicate surface {} (already declared by another contribution of this plugin)",
                        surface.as_str()
                    ),
                ))
            } else if contrib.extension_point == ExtensionPoint::IssueProvider
                && let Some(first) = &accepted_issue_provider
            {
                Some((
                    RejectionKind::Duplicate,
                    format!(
                        "a plugin may declare one IssueProvider contribution; {first} is already the issue provider"
                    ),
                ))
            } else {
                None
            };
            if let Some((kind, reason)) = rejection {
                neg.unsupported_contributions.push(contrib.clone());
                neg.rejected_contributions.push(ContributionRejection {
                    contribution: contrib.clone(),
                    kind,
                    reason,
                });
            } else {
                accepted_ids.insert(contrib.id.as_str().to_string());
                if let Some(surface) = &contrib.surface {
                    accepted_surfaces.insert(surface.as_str().to_string());
                }
                if contrib.extension_point == ExtensionPoint::IssueProvider {
                    accepted_issue_provider = Some(contrib.id.as_str().to_string());
                }
                neg.accepted_contributions.push(contrib.clone());
            }
        }

        Ok(neg)
    }

    /// Negotiate a runnable plugin spec, adding mode and cadence checks that
    /// cannot be decided from a manifest alone.
    pub fn negotiate_spec(&self, spec: &PluginSpec) -> Result<NegotiatedManifest, PluginApiError> {
        let mut neg = self.negotiate_in_mode(&spec.manifest, Some(spec.mode))?;
        // Runtime `register` must match an accepted declaration. Repeating an
        // identical registration is idempotent; registrations cannot add new
        // contributions after startup.
        neg.supported_extension_points.retain(|point| {
            self.support_for(point).is_some_and(|row| {
                row.state == SupportState::Wired && row.modes.contains(&spec.mode)
            })
        });
        let background = Capability::new("background", "sync");
        if spec.background
            && spec.mode == PluginMode::Resident
            && spec.manifest.capabilities.contains(&background)
        {
            neg.denied.remove(&background);
            neg.granted.insert(background);
        }
        Ok(neg)
    }
}

fn mode_or_cadence_rejection(
    row: &ExtensionPointSupport,
    contribution: &Contribution,
    mode: PluginMode,
) -> Option<String> {
    if !row.modes.contains(&mode) {
        Some(format!(
            "extension point {} does not support mode {}; supported modes: {}",
            contribution.extension_point.wire_name(),
            mode.wire_name(),
            row.mode_names().join(",")
        ))
    } else if !row.cadences.contains(&contribution.cadence.kind()) {
        Some(format!(
            "extension point {} does not support cadence {}; supported cadences: {}",
            contribution.extension_point.wire_name(),
            contribution.cadence.kind().as_str(),
            row.cadence_names().join(",")
        ))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditDecision {
    Granted,
    Denied,
}

/// How a granted `host.call` ended, recorded on its audit entry after dispatch. `None` on the entry until reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditOutcome {
    /// The control API answered with a result.
    Succeeded,
    /// The call ended in a typed error: a dispatch error, a timeout, a rate limit, or the dispatcher being down.
    Failed(RpcErrorCode),
    /// The plugin's session closed before the call ran.
    Abandoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditTargetClass {
    Surface,
    State,
    Notify,
    Network,
    Run,
    Io,
    Host,
    Unknown,
}

pub const MAX_AUDIT_ENTRIES: usize = 1024;
pub const MAX_AUDIT_STRING_BYTES: usize = 256;
/// Audit entries older than this are hidden on reads and removed on writes.
/// Retention uses wall-clock timestamps, applies without a timer on each write
/// and read, and keeps only the expired leading run in sequence order. Each
/// entry owns at most three capped strings (capability, operation, target),
/// so the count bound also bounds their combined string bytes to
/// `3 * MAX_AUDIT_STRING_BYTES` per entry, in addition to the plugin id.
/// If the clock is unavailable, an entry stamped at 0 is treated as maximally
/// old once the clock recovers.
pub const MAX_AUDIT_AGE_MS: u64 = 24 * 60 * 60 * 1000;
pub const MAX_PLUGIN_JSON_DEPTH: usize = 32;
pub const MAX_STATE_KEYS: usize = 256;
pub const MAX_STATE_KEY_BYTES: usize = 256;
pub const MAX_STATE_VALUE_BYTES: usize = 64 * 1024;
pub const MAX_STATE_TOTAL_BYTES: usize = 1 << 20;
pub const MAX_RETAINED_EVENTS: usize = 256;
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 64 * 1024;
pub const MAX_VIEW_ROWS: usize = 256;
pub const MAX_VIEW_SPANS: usize = 4096;
pub const MAX_VIEW_TEXT_BYTES: usize = 128 * 1024;
pub const MAX_MANIFEST_CONTRIBUTIONS: usize = 64;
pub const MAX_MANIFEST_METADATA_ENTRIES: usize = 32;
pub const MAX_MANIFEST_METADATA_KEY_BYTES: usize = 256;
pub const MAX_MANIFEST_METADATA_VALUE_BYTES: usize = 1024;
pub const MAX_MANIFEST_CONTRIBUTION_LABEL_BYTES: usize = 256;
pub const MAX_MANIFEST_CONTRIBUTION_CAPS_BYTES: usize = 4 * 1024;
pub const MAX_MANIFEST_CONTRIBUTION_CHORD_BYTES: usize = 256;
pub const MAX_PLUGIN_IDENTIFIER_BYTES: usize = 128;
pub const MAX_MANIFEST_CAPABILITIES: usize = 64;
pub const MAX_ALERT_SOURCE_BYTES: usize = 128;
pub const MAX_ALERT_MESSAGE_BYTES: usize = 4 * 1024;
pub const MAX_PLUGIN_SUBSCRIPTIONS: usize = 64;
pub const MAX_EVENT_KIND_BYTES: usize = 128;
pub const MAX_PLUGIN_SURFACES: usize = MAX_MANIFEST_CONTRIBUTIONS;
pub const MAX_PLUGIN_RETAINED_BYTES: usize = 8 * 1024 * 1024;

fn validate_manifest_bounds(manifest: &PluginManifest) -> Result<(), PluginApiError> {
    for (what, size) in [
        ("plugin identifier bytes", manifest.id.as_str().len()),
        ("plugin name bytes", manifest.name.len()),
        ("plugin version bytes", manifest.version.len()),
    ] {
        if size > MAX_PLUGIN_IDENTIFIER_BYTES {
            return Err(quota_error(what, size, MAX_PLUGIN_IDENTIFIER_BYTES));
        }
    }
    if manifest.contributions.len() > MAX_MANIFEST_CONTRIBUTIONS {
        return Err(quota_error(
            "manifest contributions",
            manifest.contributions.len(),
            MAX_MANIFEST_CONTRIBUTIONS,
        ));
    }
    if manifest.capabilities.len() > MAX_MANIFEST_CAPABILITIES {
        return Err(quota_error(
            "manifest capabilities",
            manifest.capabilities.len(),
            MAX_MANIFEST_CAPABILITIES,
        ));
    }
    for capability in &manifest.capabilities {
        if capability.as_str().len() > MAX_PLUGIN_IDENTIFIER_BYTES {
            return Err(quota_error(
                "capability identifier bytes",
                capability.as_str().len(),
                MAX_PLUGIN_IDENTIFIER_BYTES,
            ));
        }
    }
    for contribution in &manifest.contributions {
        if contribution.label.len() > MAX_MANIFEST_CONTRIBUTION_LABEL_BYTES {
            return Err(quota_error(
                "contribution label bytes",
                contribution.label.len(),
                MAX_MANIFEST_CONTRIBUTION_LABEL_BYTES,
            ));
        }
        if let Some(chord) = &contribution.chord
            && chord.len() > MAX_MANIFEST_CONTRIBUTION_CHORD_BYTES
        {
            return Err(quota_error(
                "contribution chord bytes",
                chord.len(),
                MAX_MANIFEST_CONTRIBUTION_CHORD_BYTES,
            ));
        }
        match json_footprint(&contribution.caps, MAX_PLUGIN_JSON_DEPTH) {
            Ok(size) if size <= MAX_MANIFEST_CONTRIBUTION_CAPS_BYTES => {}
            Ok(size) => {
                return Err(quota_error(
                    "contribution caps bytes",
                    size,
                    MAX_MANIFEST_CONTRIBUTION_CAPS_BYTES,
                ));
            }
            Err(QuotaBreach::Depth) => {
                return Err(quota_error(
                    "contribution caps depth",
                    MAX_PLUGIN_JSON_DEPTH + 1,
                    MAX_PLUGIN_JSON_DEPTH,
                ));
            }
        }
        for (what, size) in [
            (
                "contribution identifier bytes",
                contribution.id.as_str().len(),
            ),
            (
                "surface identifier bytes",
                contribution
                    .surface
                    .as_ref()
                    .map_or(0, |surface| surface.as_str().len()),
            ),
        ] {
            if size > MAX_PLUGIN_IDENTIFIER_BYTES {
                return Err(quota_error(what, size, MAX_PLUGIN_IDENTIFIER_BYTES));
            }
        }
        if contribution.metadata.len() > MAX_MANIFEST_METADATA_ENTRIES {
            return Err(quota_error(
                "contribution metadata entries",
                contribution.metadata.len(),
                MAX_MANIFEST_METADATA_ENTRIES,
            ));
        }
        for (key, value) in &contribution.metadata {
            if key.len() > MAX_MANIFEST_METADATA_KEY_BYTES {
                return Err(quota_error(
                    "contribution metadata key bytes",
                    key.len(),
                    MAX_MANIFEST_METADATA_KEY_BYTES,
                ));
            }
            if value.len() > MAX_MANIFEST_METADATA_VALUE_BYTES {
                return Err(quota_error(
                    "contribution metadata value bytes",
                    value.len(),
                    MAX_MANIFEST_METADATA_VALUE_BYTES,
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct AuditLogEntry {
    pub plugin: PluginId,
    pub capability: Capability,
    pub operation: String,
    pub decision: AuditDecision,
    pub timestamp_ms: u64,
    pub seq: u64,
    pub generation: u64,
    pub target_class: AuditTargetClass,
    pub target: Option<String>,
    /// Dispatch outcome of a granted `host.call`; `None` for every other entry and until the outcome is reported.
    pub outcome: Option<AuditOutcome>,
    /// Resident session generation (the host's `SessionGen`) that made a `host.call`.
    /// `None` for every other entry and for calls made without a live session.
    pub session: Option<u64>,
}

fn bound_audit_string(value: &str) -> String {
    const MARKER: &str = "…";
    if value.len() <= MAX_AUDIT_STRING_BYTES {
        return value.to_string();
    }
    let mut end = MAX_AUDIT_STRING_BYTES - MARKER.len();
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MARKER}", &value[..end])
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub enum IoStatus {
    Accepted,
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct IoResult {
    pub status: IoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct IoRequest {
    pub scheme: String,
    pub target: String,
    pub payload: serde_json::Value,
}

impl IoRequest {
    pub fn network(method: &str, url: &str) -> Self {
        Self {
            scheme: "network".into(),
            target: url.into(),
            payload: serde_json::json!({ "method": method }),
        }
    }

    pub fn run(cmd: &str, args: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
        Self {
            scheme: "run".into(),
            target: cmd.into(),
            payload: serde_json::json!({ "args": args }),
        }
    }

    pub fn required_capability(&self) -> Capability {
        match self.scheme.as_str() {
            "network" => Capability::new("network", host_from_url(&self.target)),
            "run" => Capability::new("run", &self.target),
            other => Capability::new(other, &self.target),
        }
    }
}

/// Derive the `network:` capability target from a URL: the authority's host,
/// without scheme, userinfo, port, path, query or fragment, lowercased so it
/// compares against a declared `network:<host>` case-insensitively. IPv6
/// literals keep their brackets (`[::1]`) and are never split on their colons.
fn host_from_url(url: &str) -> String {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    // A backslash ends the authority too: WHATWG URL parsers (the `url`
    // crate, browsers) read `\` as `/` in http(s) URLs, so
    // `http://evil.example\@good.example/` connects to `evil.example`.
    let authority = after_scheme
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let host = match host_port.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((literal, _port)) => &host_port[..literal.len() + 2],
            None => host_port,
        },
        None => host_port.split(':').next().unwrap_or(host_port),
    };
    host.to_ascii_lowercase()
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Alert {
    pub source: String,
    pub message: String,
}

impl Alert {
    pub fn new(source: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            message: msg.into(),
        }
    }
}

pub struct PluginRuntime {
    manifest: NegotiatedManifest,
    audit: Vec<AuditLogEntry>,
    next_audit_seq: u64,
    audit_evicted: u64,
    audit_expired: u64,
    generation: u64,
    /// Keyed by `(plugin id, key)` rather than a joined string, so a plugin
    /// id containing `:` can never alias another plugin's key.
    state: BTreeMap<(String, String), (serde_json::Value, usize)>,
    state_bytes: usize,
    host_values: BTreeMap<String, serde_json::Value>,
    subscriptions: std::collections::HashSet<(PluginId, EventKind)>,
    registered_contributions: std::collections::HashSet<ContributionId>,
    events: Vec<Event>,
    event_bytes: usize,
    view_bytes: usize,
    events_evicted: u64,
    surface_caps: BTreeMap<SurfaceId, Capability>,
    views: SurfaceCache,
}

impl PluginRuntime {
    pub fn new(manifest: NegotiatedManifest) -> Self {
        let surface_caps = manifest
            .accepted_contributions
            .iter()
            .filter_map(|c| {
                c.surface
                    .clone()
                    .zip(surface_capability_for(&c.extension_point))
            })
            .collect();
        Self {
            manifest,
            audit: Vec::new(),
            next_audit_seq: 0,
            audit_evicted: 0,
            audit_expired: 0,
            generation: 0,
            state: Default::default(),
            state_bytes: 0,
            host_values: Default::default(),
            subscriptions: Default::default(),
            registered_contributions: Default::default(),
            events: Default::default(),
            event_bytes: 0,
            view_bytes: 0,
            events_evicted: 0,
            surface_caps,
            views: SurfaceCache::default(),
        }
    }

    #[must_use]
    pub fn with_host_value(mut self, key: &str, val: serde_json::Value) -> Self {
        self.host_values.insert(key.to_string(), val);
        self
    }

    pub fn register(
        &mut self,
        plugin: PluginId,
        contribution: Contribution,
    ) -> Result<(), PluginApiError> {
        if !self
            .manifest
            .supported_extension_points
            .contains(&contribution.extension_point)
        {
            return Err(PluginApiError::UnsupportedExtensionPoint(
                contribution.extension_point.wire_name().to_string(),
            ));
        }
        let Some(declared) = self
            .manifest
            .accepted_contributions
            .iter()
            .find(|declared| declared.id == contribution.id)
        else {
            return Err(PluginApiError::UndeclaredContribution(
                contribution.id.as_str().to_string(),
            ));
        };
        if declared.extension_point != contribution.extension_point {
            return Err(PluginApiError::ContributionTypeMismatch {
                id: contribution.id.as_str().to_string(),
                declared: declared.extension_point.wire_name().to_string(),
                registered: contribution.extension_point.wire_name().to_string(),
            });
        }
        if declared != &contribution {
            return Err(PluginApiError::ContributionChanged(
                contribution.id.as_str().to_string(),
            ));
        }
        if self.registered_contributions.contains(&contribution.id) {
            return Ok(());
        }
        if let Some(cap) = surface_capability_for(&contribution.extension_point) {
            self.audit(plugin, cap, "register")?;
        }
        self.registered_contributions.insert(contribution.id);
        Ok(())
    }

    pub fn subscribe(&mut self, plugin: PluginId, kind: EventKind) -> Result<(), PluginApiError> {
        let kind_bytes = event_kind_bytes(&kind);
        if kind_bytes > MAX_EVENT_KIND_BYTES {
            return Err(quota_error(
                "event kind bytes",
                kind_bytes,
                MAX_EVENT_KIND_BYTES,
            ));
        }
        let key = (plugin.clone(), kind);
        if self.subscriptions.contains(&key) {
            return Ok(());
        }
        let plugin_count = self
            .subscriptions
            .iter()
            .filter(|(subscribed_plugin, _)| subscribed_plugin == &plugin)
            .count();
        if plugin_count >= MAX_PLUGIN_SUBSCRIPTIONS {
            return Err(quota_error(
                "plugin subscriptions",
                plugin_count.saturating_add(1),
                MAX_PLUGIN_SUBSCRIPTIONS,
            ));
        }
        self.subscriptions.insert(key);
        Ok(())
    }

    pub fn subscriptions(&self) -> &std::collections::HashSet<(PluginId, EventKind)> {
        &self.subscriptions
    }

    /// Forget every event subscription. Subscriptions belong to the process
    /// that sent them, so the host clears them when a respawned process takes
    /// over; the new process subscribes again for itself.
    pub fn clear_subscriptions(&mut self) {
        self.subscriptions.clear();
    }

    /// Authorize an application view without mixing its widget tree into the
    /// statusbar View cache. The host retains the last validated app frame.
    pub fn authorize_app_update(
        &mut self,
        plugin: PluginId,
        surface: &SurfaceId,
    ) -> Result<(), PluginApiError> {
        let surface_bytes = surface.as_str().len();
        if surface_bytes > MAX_PLUGIN_IDENTIFIER_BYTES {
            return Err(quota_error(
                "surface identifier bytes",
                surface_bytes,
                MAX_PLUGIN_IDENTIFIER_BYTES,
            ));
        }
        let cap = self
            .surface_caps
            .get(surface)
            .filter(|c| c.as_str() == "surface:app")
            .cloned()
            .unwrap_or_else(|| Capability::new("surface", "unknown"));
        self.audit(plugin, cap, "app.update")
    }

    /// Authorize a row-field update against the contribution's negotiated
    /// `surface:rowfield` grant. The host performs the field/contribution
    /// lookup; this method keeps the audit and surface capability check in the
    /// same runtime boundary as app updates.
    pub fn authorize_row_field_update(
        &mut self,
        plugin: PluginId,
        surface: &SurfaceId,
    ) -> Result<(), PluginApiError> {
        let surface_bytes = surface.as_str().len();
        if surface_bytes > MAX_PLUGIN_IDENTIFIER_BYTES {
            return Err(quota_error(
                "surface identifier bytes",
                surface_bytes,
                MAX_PLUGIN_IDENTIFIER_BYTES,
            ));
        }
        let cap = self
            .surface_caps
            .get(surface)
            .filter(|c| c.as_str() == "surface:rowfield")
            .cloned()
            .unwrap_or_else(|| Capability::new("surface", "unknown"));
        self.audit(plugin, cap, "rowfield.update")
    }

    /// The capability a statusbar-style `update` / `invalidate` is audited
    /// against. App and row-field surfaces have their own authorization paths
    /// and never render from the View cache, so they are rejected before
    /// checking grants for the fallback `surface:unknown` capability.
    fn view_surface_capability(&self, surface: &SurfaceId) -> Capability {
        self.surface_caps
            .get(surface)
            .filter(|c| !matches!(c.as_str(), "surface:app" | "surface:rowfield"))
            .cloned()
            .unwrap_or_else(|| Capability::new("surface", "unknown"))
    }

    fn deny_view_operation(&mut self, plugin: PluginId, operation: &str) -> PluginApiError {
        let capability = Capability::new("surface", "unknown");
        self.push_audit(
            plugin,
            capability.clone(),
            operation,
            AuditDecision::Denied,
            None,
        );
        PluginApiError::CapabilityDenied {
            capability,
            operation: operation.to_string(),
        }
    }

    fn is_app_or_row_field_surface(&self, surface: &SurfaceId) -> bool {
        matches!(
            self.surface_caps.get(surface).map(Capability::as_str),
            Some("surface:app" | "surface:rowfield")
        )
    }

    pub fn update(
        &mut self,
        plugin: PluginId,
        surface: SurfaceId,
        view: View,
    ) -> Result<UpdateResult, PluginApiError> {
        let surface_bytes = surface.as_str().len();
        if surface_bytes > MAX_PLUGIN_IDENTIFIER_BYTES {
            return Err(quota_error(
                "surface identifier bytes",
                surface_bytes,
                MAX_PLUGIN_IDENTIFIER_BYTES,
            ));
        }
        if self.is_app_or_row_field_surface(&surface) {
            return Err(self.deny_view_operation(plugin, "update"));
        }
        let cap = self.view_surface_capability(&surface);
        self.audit(plugin, cap, "update")?;
        let (rows, spans, text_bytes) = view_footprint(&view);
        if rows > MAX_VIEW_ROWS {
            return Err(quota_error("view rows", rows, MAX_VIEW_ROWS));
        }
        if spans > MAX_VIEW_SPANS {
            return Err(quota_error("view spans", spans, MAX_VIEW_SPANS));
        }
        if text_bytes > MAX_VIEW_TEXT_BYTES {
            return Err(quota_error(
                "view text bytes",
                text_bytes,
                MAX_VIEW_TEXT_BYTES,
            ));
        }
        if !self.views.surfaces.contains_key(&surface)
            && self.views.surfaces.len() >= MAX_PLUGIN_SURFACES
        {
            return Err(quota_error(
                "plugin surfaces",
                self.views.surfaces.len().saturating_add(1),
                MAX_PLUGIN_SURFACES,
            ));
        }
        let new_view_bytes =
            retained_surface_bytes_from_footprint(&surface, (rows, spans, text_bytes));
        let old_view_bytes = self.views.retained_surface_bytes(&surface);
        let non_event_retained = self
            .state_bytes
            .saturating_add(self.view_bytes)
            .saturating_sub(old_view_bytes)
            .saturating_add(new_view_bytes);
        if non_event_retained > MAX_PLUGIN_RETAINED_BYTES {
            return Err(quota_error(
                "plugin retained bytes",
                non_event_retained,
                MAX_PLUGIN_RETAINED_BYTES,
            ));
        }
        self.evict_events_to_fit(MAX_PLUGIN_RETAINED_BYTES - non_event_retained);
        self.view_bytes = self
            .view_bytes
            .saturating_sub(old_view_bytes)
            .saturating_add(new_view_bytes);
        Ok(self.views.update(surface, view))
    }

    pub fn invalidate(
        &mut self,
        plugin: PluginId,
        surface: SurfaceId,
    ) -> Result<(), PluginApiError> {
        if self.is_app_or_row_field_surface(&surface) {
            return Err(self.deny_view_operation(plugin, "invalidate"));
        }
        let cap = self.view_surface_capability(&surface);
        self.audit(plugin, cap, "invalidate")?;
        self.views.invalidate(&surface);
        Ok(())
    }

    pub fn view(&self, surface: &SurfaceId) -> Option<&View> {
        self.views.view(surface)
    }

    pub fn is_dirty(&self, surface: &SurfaceId) -> bool {
        self.views.is_dirty(surface)
    }

    pub fn emit(&mut self, _plugin: PluginId, event: Event) -> Result<(), PluginApiError> {
        let event_kind_bytes = event_kind_bytes(&event.kind);
        if event_kind_bytes > MAX_EVENT_KIND_BYTES {
            return Err(quota_error(
                "event kind bytes",
                event_kind_bytes,
                MAX_EVENT_KIND_BYTES,
            ));
        }
        let payload_bytes = match json_footprint(&event.payload, MAX_PLUGIN_JSON_DEPTH) {
            Err(QuotaBreach::Depth) => {
                return Err(quota_error(
                    "event payload depth",
                    MAX_PLUGIN_JSON_DEPTH + 1,
                    MAX_PLUGIN_JSON_DEPTH,
                ));
            }
            Ok(size) if size > MAX_EVENT_PAYLOAD_BYTES => {
                return Err(quota_error(
                    "event payload bytes",
                    size,
                    MAX_EVENT_PAYLOAD_BYTES,
                ));
            }
            Ok(size) => size,
        };
        let event_bytes = retained_event_bytes(&event, payload_bytes);
        let non_event_retained = self.state_bytes.saturating_add(self.view_bytes);
        if non_event_retained.saturating_add(event_bytes) > MAX_PLUGIN_RETAINED_BYTES {
            return Err(quota_error(
                "plugin retained bytes",
                non_event_retained.saturating_add(event_bytes),
                MAX_PLUGIN_RETAINED_BYTES,
            ));
        }
        self.evict_events_to_fit(MAX_PLUGIN_RETAINED_BYTES - non_event_retained - event_bytes);
        if self.events.len() == MAX_RETAINED_EVENTS {
            let evict_count = (MAX_RETAINED_EVENTS / 4).max(1);
            self.evict_oldest_events(evict_count);
        }
        self.event_bytes = self.event_bytes.saturating_add(event_bytes);
        self.events.push(event);
        Ok(())
    }

    fn evict_events_to_fit(&mut self, event_budget: usize) {
        while self.event_bytes > event_budget && !self.events.is_empty() {
            self.evict_oldest_events(1);
        }
    }

    fn evict_oldest_events(&mut self, count: usize) {
        let count = count.min(self.events.len());
        let evicted_bytes = self.events[..count]
            .iter()
            .map(|event| {
                let payload_bytes =
                    json_footprint(&event.payload, MAX_PLUGIN_JSON_DEPTH).unwrap_or(usize::MAX);
                retained_event_bytes(event, payload_bytes)
            })
            .fold(0_usize, usize::saturating_add);
        self.events.drain(..count);
        self.event_bytes = self.event_bytes.saturating_sub(evicted_bytes);
        self.events_evicted = self.events_evicted.saturating_add(count as u64);
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn events_evicted(&self) -> u64 {
        self.events_evicted
    }

    pub fn host_value(
        &self,
        _plugin: PluginId,
        key: &str,
    ) -> Result<Option<serde_json::Value>, PluginApiError> {
        Ok(self.host_values.get(key).cloned())
    }

    fn audit(
        &mut self,
        plugin: PluginId,
        capability: Capability,
        operation: &str,
    ) -> Result<(), PluginApiError> {
        if self.manifest.granted.contains(&capability) {
            self.push_audit(plugin, capability, operation, AuditDecision::Granted, None);
            Ok(())
        } else {
            self.push_audit(
                plugin,
                capability.clone(),
                operation,
                AuditDecision::Denied,
                None,
            );
            Err(PluginApiError::CapabilityDenied {
                capability,
                operation: operation.to_string(),
            })
        }
    }

    pub fn io(&mut self, _plugin: PluginId, req: IoRequest) -> Result<IoResult, PluginApiError> {
        // I/O is reserved at the host boundary. Keep the core entry point
        // equally explicit: unsupported work is not a successful grant and
        // must not create an authorization audit record.
        Err(PluginApiError::UnsupportedIo(req.scheme))
    }

    pub fn notify(&mut self, plugin: PluginId, alert: Alert) -> Result<(), PluginApiError> {
        if alert.source.len() > MAX_ALERT_SOURCE_BYTES {
            return Err(quota_error(
                "alert source bytes",
                alert.source.len(),
                MAX_ALERT_SOURCE_BYTES,
            ));
        }
        if alert.message.len() > MAX_ALERT_MESSAGE_BYTES {
            return Err(quota_error(
                "alert message bytes",
                alert.message.len(),
                MAX_ALERT_MESSAGE_BYTES,
            ));
        }
        let cap = Capability::parse(&format!("notify:{}", alert.source))
            .unwrap_or_else(|| Capability("unknown".into()));
        self.audit(plugin, cap, "notify")?;
        Ok(())
    }

    pub fn state_set(
        &mut self,
        plugin: PluginId,
        key: &str,
        val: serde_json::Value,
    ) -> Result<(), PluginApiError> {
        let state_key = (plugin.as_str().to_string(), key.to_string());
        let cap = Capability::new("state", plugin.as_str());
        self.audit(plugin, cap, "state.set")?;
        if key.len() > MAX_STATE_KEY_BYTES {
            return Err(quota_error(
                "state key bytes",
                key.len(),
                MAX_STATE_KEY_BYTES,
            ));
        }
        let value_bytes = match json_footprint(&val, MAX_PLUGIN_JSON_DEPTH) {
            Ok(size) if size <= MAX_STATE_VALUE_BYTES => size,
            Ok(size) => {
                return Err(quota_error(
                    "state value bytes",
                    size,
                    MAX_STATE_VALUE_BYTES,
                ));
            }
            Err(QuotaBreach::Depth) => {
                return Err(quota_error(
                    "state value depth",
                    MAX_PLUGIN_JSON_DEPTH + 1,
                    MAX_PLUGIN_JSON_DEPTH,
                ));
            }
        };
        // Accounted as the former `"<plugin>:<key>"` string plus the value.
        let entry_bytes = state_key
            .0
            .len()
            .saturating_add(1)
            .saturating_add(state_key.1.len())
            .saturating_add(value_bytes);
        let old_bytes = self.state.get(&state_key).map_or(0, |(_, bytes)| *bytes);
        if old_bytes == 0 && self.state.len() >= MAX_STATE_KEYS {
            return Err(quota_error(
                "state keys",
                self.state.len().saturating_add(1),
                MAX_STATE_KEYS,
            ));
        }
        let new_total = self
            .state_bytes
            .saturating_sub(old_bytes)
            .saturating_add(entry_bytes);
        if new_total > MAX_STATE_TOTAL_BYTES {
            return Err(quota_error(
                "state total bytes",
                new_total,
                MAX_STATE_TOTAL_BYTES,
            ));
        }
        let non_event_retained = new_total.saturating_add(self.view_bytes);
        if non_event_retained > MAX_PLUGIN_RETAINED_BYTES {
            return Err(quota_error(
                "plugin retained bytes",
                non_event_retained,
                MAX_PLUGIN_RETAINED_BYTES,
            ));
        }
        self.evict_events_to_fit(MAX_PLUGIN_RETAINED_BYTES - non_event_retained);
        self.state_bytes = new_total;
        self.state.insert(state_key, (val, entry_bytes));
        Ok(())
    }

    pub fn state_get(
        &mut self,
        plugin: PluginId,
        key: &str,
    ) -> Result<Option<serde_json::Value>, PluginApiError> {
        let state_key = (plugin.as_str().to_string(), key.to_string());
        let cap = Capability::new("state", plugin.as_str());
        self.audit(plugin, cap, "state.get")?;
        Ok(self.state.get(&state_key).map(|(value, _)| value.clone()))
    }

    /// Visible audit entries. Expired leading entries are hidden on every
    /// read; physical eviction and its counter update happen on the next write.
    pub fn audit_log(&self) -> &[AuditLogEntry] {
        self.audit_log_at(u64::try_from(crate::util::now_ms()).unwrap_or(0))
    }

    fn audit_log_at(&self, now_ms: u64) -> &[AuditLogEntry] {
        &self.audit[self.expired_prefix_len(now_ms)..]
    }

    fn expired_prefix_len(&self, now_ms: u64) -> usize {
        self.audit
            .iter()
            .take_while(|entry| entry.timestamp_ms.saturating_add(MAX_AUDIT_AGE_MS) < now_ms)
            .count()
    }

    pub fn audit_evicted(&self) -> u64 {
        self.audit_evicted
    }

    /// Number of entries expired by age, including entries hidden on reads
    /// that have not yet been physically drained by a write.
    pub fn audit_expired(&self) -> u64 {
        self.audit_expired_at(u64::try_from(crate::util::now_ms()).unwrap_or(0))
    }

    fn audit_expired_at(&self, now_ms: u64) -> u64 {
        self.audit_expired
            .saturating_add(self.expired_prefix_len(now_ms) as u64)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn begin_generation(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.generation
    }

    fn push_audit(
        &mut self,
        plugin: PluginId,
        capability: Capability,
        operation: &str,
        decision: AuditDecision,
        target: Option<&str>,
    ) {
        let now_ms = u64::try_from(crate::util::now_ms()).unwrap_or(0);
        self.push_audit_at(plugin, capability, operation, decision, target, now_ms);
    }

    fn push_audit_at(
        &mut self,
        plugin: PluginId,
        capability: Capability,
        operation: &str,
        decision: AuditDecision,
        target: Option<&str>,
        now_ms: u64,
    ) {
        let expired = self.expired_prefix_len(now_ms);
        if expired > 0 {
            self.audit.drain(..expired);
            self.audit_expired = self.audit_expired.saturating_add(expired as u64);
        }

        if self.audit.len() == MAX_AUDIT_ENTRIES {
            let evict_count = (MAX_AUDIT_ENTRIES / 4).max(1);
            self.audit.drain(..evict_count);
            self.audit_evicted = self.audit_evicted.saturating_add(evict_count as u64);
        }

        self.next_audit_seq = self
            .next_audit_seq
            .checked_add(1)
            .expect("plugin audit sequence exhausted");
        self.audit.push(AuditLogEntry {
            plugin,
            target_class: match capability.kind() {
                "surface" => AuditTargetClass::Surface,
                "state" => AuditTargetClass::State,
                "notify" => AuditTargetClass::Notify,
                "network" => AuditTargetClass::Network,
                "run" => AuditTargetClass::Run,
                "host" => AuditTargetClass::Host,
                "" => AuditTargetClass::Unknown,
                _ => AuditTargetClass::Io,
            },
            capability: Capability(bound_audit_string(capability.as_str())),
            operation: bound_audit_string(operation),
            decision,
            timestamp_ms: now_ms,
            seq: self.next_audit_seq,
            generation: self.generation,
            target: target.map(bound_audit_string),
            outcome: None,
            session: None,
        });
    }

    /// Record the independent control-scope decision for a `host.call` before
    /// the request crosses onto the generic control dispatcher. Host calls do
    /// not use manifest `Capability` grants, so they cannot go through
    /// the runtime's private capability-audit helper; `host:<catalog-id>` keeps
    /// these decisions in the same audit stream as surface and I/O grants.
    pub fn record_host_call_decision(
        &mut self,
        plugin: PluginId,
        capability_id: &str,
        decision: AuditDecision,
        target: Option<&str>,
    ) {
        self.push_audit(
            plugin,
            Capability::new("host", capability_id),
            "host.call",
            decision,
            target,
        );
    }

    /// [`Self::record_host_call_decision`] plus the resident session generation that issued the call.
    pub fn record_host_call_decision_in_session(
        &mut self,
        plugin: PluginId,
        capability_id: &str,
        decision: AuditDecision,
        target: Option<&str>,
        session: Option<u64>,
    ) {
        self.record_host_call_decision(plugin, capability_id, decision, target);
        if let Some(entry) = self.audit.last_mut() {
            entry.session = session;
        }
    }

    /// Sequence number of the most recently pushed audit entry (0 before any). Read it right after `record_host_call_decision`
    /// to name that entry in a later `record_host_call_outcome`.
    pub fn last_audit_seq(&self) -> u64 {
        self.next_audit_seq
    }

    /// Attach the dispatch outcome to the granted `host.call` entry `(generation, seq)`. Returns whether it was applied. Refused
    /// (false, nothing changes) when the entry is gone (expired or evicted), is not a granted `host.call`, belongs to another
    /// generation, or already has an outcome: an outcome is set exactly once and never rewritten.
    pub fn record_host_call_outcome(
        &mut self,
        generation: u64,
        seq: u64,
        outcome: AuditOutcome,
    ) -> bool {
        let Ok(index) = self.audit.binary_search_by_key(&seq, |entry| entry.seq) else {
            return false;
        };
        let entry = &mut self.audit[index];
        if entry.generation != generation
            || entry.operation != "host.call"
            || entry.decision != AuditDecision::Granted
            || entry.outcome.is_some()
        {
            return false;
        }
        entry.outcome = Some(outcome);
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuotaBreach {
    Depth,
}

fn quota_error(what: &'static str, size: usize, limit: usize) -> PluginApiError {
    PluginApiError::QuotaExceeded { what, size, limit }
}

/// Estimate decoded JSON storage without allocating. Each node reserves eight
/// bytes in addition to UTF-8 string and object-key bytes.
fn json_footprint(value: &serde_json::Value, max_depth: usize) -> Result<usize, QuotaBreach> {
    fn add(total: &mut usize, amount: usize) {
        *total = total.saturating_add(amount);
    }

    fn walk(
        value: &serde_json::Value,
        depth: usize,
        max_depth: usize,
        total: &mut usize,
    ) -> Result<(), QuotaBreach> {
        if depth > max_depth {
            return Err(QuotaBreach::Depth);
        }
        add(total, 8);
        match value {
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
            serde_json::Value::String(text) => add(total, text.len()),
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, depth + 1, max_depth, total)?;
                }
            }
            serde_json::Value::Object(fields) => {
                for (key, item) in fields {
                    add(total, key.len());
                    walk(item, depth + 1, max_depth, total)?;
                }
            }
        }
        Ok(())
    }

    let mut total = 0;
    walk(value, 0, max_depth, &mut total)?;
    Ok(total)
}

fn view_footprint(view: &View) -> (usize, usize, usize) {
    fn count_spans(spans: &[Span], count: &mut usize, text_bytes: &mut usize) {
        for span in spans {
            *count = count.saturating_add(1);
            *text_bytes = text_bytes
                .saturating_add(span.text.len())
                .saturating_add(span.slot.as_ref().map_or(0, String::len));
        }
    }

    let rows = if view.rows.is_empty() {
        1
    } else {
        view.rows.len()
    };
    let mut spans = 0;
    let mut text_bytes = 0;
    count_spans(&view.spans, &mut spans, &mut text_bytes);
    for row in &view.rows {
        count_spans(row, &mut spans, &mut text_bytes);
    }
    (rows, spans, text_bytes)
}

fn retained_view_bytes_from_footprint(rows: usize, spans: usize, text_bytes: usize) -> usize {
    std::mem::size_of::<View>()
        .saturating_add(rows.saturating_mul(std::mem::size_of::<Vec<Span>>()))
        .saturating_add(spans.saturating_mul(std::mem::size_of::<Span>()))
        .saturating_add(text_bytes)
}

fn retained_surface_bytes(surface: &SurfaceId, view: &View) -> usize {
    retained_surface_bytes_from_footprint(surface, view_footprint(view))
}

fn retained_surface_bytes_from_footprint(
    surface: &SurfaceId,
    (rows, spans, text_bytes): (usize, usize, usize),
) -> usize {
    std::mem::size_of::<SurfaceId>()
        .saturating_add(surface.as_str().len())
        .saturating_add(std::mem::size_of::<(View, bool)>())
        .saturating_add(retained_view_bytes_from_footprint(rows, spans, text_bytes))
}

fn event_kind_bytes(kind: &EventKind) -> usize {
    match kind {
        EventKind::Custom(name) => name.len(),
        _ => 0,
    }
}

fn retained_event_bytes(event: &Event, payload_bytes: usize) -> usize {
    std::mem::size_of::<Event>()
        .saturating_add(event_kind_bytes(&event.kind))
        .saturating_add(payload_bytes)
}

// ----------------------------------------------------------------------------
// Render model
// ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub enum StyleRole {
    Default,
    Accent,
    Warning,
    Error,
    Faint,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Span {
    pub text: String,
    pub role: StyleRole,
    /// v0.3: an optional theme-slot name the host resolves against its own token
    /// vocabulary (`chrome::S` slots). When absent — or naming a slot this host
    /// does not know — the span renders with its [`StyleRole`] instead, so an
    /// older host ignores it and an older plugin never sends it. Untrusted
    /// display data: the host resolves the name; it is never a host action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
}

impl Span {
    pub fn styled(text: impl Into<String>, role: StyleRole) -> Self {
        Self {
            text: text.into(),
            role,
            slot: None,
        }
    }

    /// A span that names a theme slot (v0.3); `role` is the fallback for a host
    /// that does not know the slot.
    pub fn slotted(text: impl Into<String>, role: StyleRole, slot: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            role,
            slot: Some(slot.into()),
        }
    }
}

/// Theme-slot names a [`Span::slot`] may carry. The host maps each name to one
/// of its own foreground palette colors; a name outside this list falls back to
/// the span's [`StyleRole`]. Background and border slots are deliberately absent.
pub const SPAN_SLOTS: [&str; 7] = [
    "text",
    "dim",
    "faint",
    "accent",
    "activity_active",
    "activity_waiting",
    "activity_done",
];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct View {
    /// The single-line content — the v0.2 compat path an older plugin keeps
    /// using. When [`View::rows`] is non-empty it is the effective content and
    /// this is the first row (or empty for a pure multi-row view).
    pub spans: Vec<Span>,
    /// v0.3: optional multi-row content (rows of spans). Empty means "single
    /// line" and the wire bytes are identical to v0.2 (skipped when empty), so
    /// an older host ignores it and an older plugin never sends it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<Vec<Span>>,
}

impl View {
    pub fn line(spans: impl IntoIterator<Item = Span>) -> Self {
        Self {
            spans: spans.into_iter().collect(),
            rows: Vec::new(),
        }
    }

    /// A multi-row view (v0.3). The first row is mirrored into [`View::spans`]
    /// so a v0.2 host still shows a sensible single line.
    pub fn multi(rows: impl IntoIterator<Item = Vec<Span>>) -> Self {
        let rows: Vec<Vec<Span>> = rows.into_iter().collect();
        let spans = rows.first().cloned().unwrap_or_default();
        Self { spans, rows }
    }

    /// The effective rows to render: the multi-row `rows` when present, else the
    /// single-line `spans` as one row. The host's row budget/truncation applies
    /// on top of this.
    pub fn effective_rows(&self) -> Vec<Vec<Span>> {
        if self.rows.is_empty() {
            vec![self.spans.clone()]
        } else {
            self.rows.clone()
        }
    }

    pub fn text_content(&self) -> String {
        if self.rows.is_empty() {
            self.spans.iter().map(|s| s.text.as_str()).collect()
        } else {
            self.rows
                .iter()
                .map(|row| row.iter().map(|s| s.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

#[derive(Debug, Clone)]
pub struct CachedView {
    pub view: View,
    pub degraded: bool,
}

impl CachedView {
    pub fn text_content(&self) -> String {
        self.view.text_content()
    }
}

#[derive(Debug, Clone, Copy)]
pub enum DegradeReason {
    RenderBudgetExceeded,
    Crash,
}

#[derive(Debug)]
pub struct UpdateResult {
    pub changed: bool,
}

#[derive(Default)]
pub struct SurfaceCache {
    surfaces: BTreeMap<SurfaceId, (View, bool)>,
}

impl SurfaceCache {
    fn retained_surface_bytes(&self, surface: &SurfaceId) -> usize {
        self.surfaces
            .get(surface)
            .map_or(0, |(view, _)| retained_surface_bytes(surface, view))
    }

    pub fn update(&mut self, surface: SurfaceId, view: View) -> UpdateResult {
        let changed = self
            .surfaces
            .get(&surface)
            .map(|(v, _)| v != &view)
            .unwrap_or(true);
        self.surfaces.insert(surface, (view, false));
        UpdateResult { changed }
    }

    pub fn invalidate(&mut self, surface: &SurfaceId) {
        if let Some((_, dirty)) = self.surfaces.get_mut(surface) {
            *dirty = true;
        }
    }

    pub fn is_dirty(&self, surface: &SurfaceId) -> bool {
        self.surfaces
            .get(surface)
            .map(|(_, dirty)| *dirty)
            .unwrap_or(true)
    }

    pub fn view(&self, surface: &SurfaceId) -> Option<&View> {
        self.surfaces.get(surface).map(|(v, _)| v)
    }

    pub fn degrade(&mut self, surface: &SurfaceId, _reason: DegradeReason) -> CachedView {
        let view = if let Some((v, _)) = self.surfaces.get(surface) {
            let mut degraded_view = v.clone();
            let marker = Span::styled(" ⚠", StyleRole::Warning);
            // Preserve the v0.2 compatibility row as well as the effective
            // content of a multi-row view.
            match degraded_view.rows.last_mut() {
                Some(row) => {
                    row.push(marker.clone());
                    degraded_view.spans.push(marker);
                }
                None => degraded_view.spans.push(marker),
            }
            degraded_view
        } else {
            View::line([Span::styled("⚠", StyleRole::Warning)])
        };

        CachedView {
            view,
            degraded: true,
        }
    }
}

// ----------------------------------------------------------------------------
// Transport
// ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HostVerb {
    Register,
    Subscribe,
    Update,
    Invalidate,
    Io,
    Notify,
    Emit,
    StateGet,
    StateSet,
    HostValue,
    /// Invoke a host capability by catalog id (`{"cap": "sessions.list",
    /// "params": {…}}`), checked against the plugin's scope set exactly as a
    /// control-API token would be. A request: carries an `id` and gets a
    /// [`RpcResponse`].
    HostCall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginCallback {
    Activate,
    OnEvent,
    Render,
    Deactivate,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
pub enum EventKind {
    Timer,
    FocusChanged,
    FileChanged,
    BusMessage,
    /// A `PaletteAction` contribution was invoked (`payload.id`).
    Action,
    /// The active worktree changed (`payload.path`, `payload.branch`).
    WorktreeChanged,
    /// A session's process exited (`payload.session`, `payload.code`).
    SessionExit,
    /// A notification was raised (`payload` = the notification).
    Notification,
    /// Anything else: a newer host's event a v0.2 plugin does not know, kept
    /// rather than dropped so it can still be logged or ignored by name.
    #[serde(untagged)]
    Custom(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Event {
    pub kind: EventKind,
    pub payload: serde_json::Value,
}

impl Event {
    pub fn new(kind: EventKind, payload: serde_json::Value) -> Self {
        Self { kind, payload }
    }
}

/// JSON-RPC projection
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct RpcMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub method: String,
    /// Defaulted so a verb that carries no arguments can be written as a bare
    /// `{"method":"..."}` — a plugin author shouldn't have to type `"params":{}`.
    #[serde(default)]
    pub params: serde_json::Value,
}

impl RpcMessage {
    pub fn request(id: u64, method: HostVerb, params: serde_json::Value) -> Self {
        Self {
            id: Some(id),
            method: method.method_name().to_string(),
            params,
        }
    }

    pub fn notification(method: PluginCallback, params: serde_json::Value) -> Self {
        Self {
            id: None,
            method: method.method_name().to_string(),
            params,
        }
    }

    pub fn method(&self) -> Option<&str> {
        Some(&self.method)
    }
}

impl HostVerb {
    pub fn method_name(self) -> &'static str {
        match self {
            HostVerb::Register => "register",
            HostVerb::Subscribe => "subscribe",
            HostVerb::Update => "update",
            HostVerb::Invalidate => "invalidate",
            HostVerb::Io => "io",
            HostVerb::Notify => "notify",
            HostVerb::Emit => "emit",
            HostVerb::StateGet => "state.get",
            HostVerb::StateSet => "state.set",
            HostVerb::HostValue => "host.value",
            HostVerb::HostCall => "host.call",
        }
    }

    /// Every verb (for wire tests and the plugin-surface coverage table).
    pub const ALL: &'static [HostVerb] = &[
        HostVerb::Register,
        HostVerb::Subscribe,
        HostVerb::Update,
        HostVerb::Invalidate,
        HostVerb::Io,
        HostVerb::Notify,
        HostVerb::Emit,
        HostVerb::StateGet,
        HostVerb::StateSet,
        HostVerb::HostValue,
        HostVerb::HostCall,
    ];
}

/// The host→plugin request method for provider extension points: params are
/// `{"seam": "issues", "op": "<trait method>", "args": {…}}`; the plugin
/// answers the request's `id` with an [`RpcResponse`] whose `result` is the
/// op's return value, or an [`RpcError`] (`unsupported` maps to the seam's
/// optional-op fall-through). See `openspec/specs/plugin-runtime`.
pub const PROVIDER_CALL_METHOD: &str = "provider.call";

impl PluginCallback {
    pub fn method_name(self) -> &'static str {
        match self {
            PluginCallback::Activate => "activate",
            PluginCallback::OnEvent => "on_event",
            PluginCallback::Render => "render",
            PluginCallback::Deactivate => "deactivate",
        }
    }
}

/// Stable support classification for extension-point and verb inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportState {
    Wired,
    SeparateAdapter,
    Reserved,
}

impl SupportState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wired => "wired",
            Self::SeparateAdapter => "separate_adapter",
            Self::Reserved => "reserved",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CadenceKind {
    OnDemand,
    Interval,
    OnEvent,
}

impl CadenceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnDemand => "on_demand",
            Self::Interval => "interval",
            Self::OnEvent => "on_event",
        }
    }
}

/// One authoritative fact row for extension-point negotiation in the general
/// compositor host. This is deliberately not a wire type: it describes what
/// the current host implements, while the wire enum remains forward-compatible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionPointSupport {
    pub extension_point: ExtensionPoint,
    pub since: ApiVersion,
    pub state: SupportState,
    pub required_capability: Option<&'static str>,
    pub modes: &'static [PluginMode],
    pub cadences: &'static [CadenceKind],
    pub callbacks: &'static [PluginCallback],
    pub owner: &'static str,
}

impl ExtensionPointSupport {
    pub fn unavailable_reason(&self) -> String {
        match self.state {
            SupportState::Wired => format!(
                "unsupported extension point {}: not enabled by this host contract",
                self.extension_point.wire_name()
            ),
            SupportState::SeparateAdapter => format!(
                "unsupported extension point {} in the general plugin host: available only through {}",
                self.extension_point.wire_name(),
                self.owner
            ),
            SupportState::Reserved => format!(
                "unsupported extension point {}: reserved by {}",
                self.extension_point.wire_name(),
                self.owner
            ),
        }
    }

    pub fn mode_names(&self) -> Vec<&'static str> {
        self.modes.iter().map(|mode| mode.wire_name()).collect()
    }

    pub fn cadence_names(&self) -> Vec<&'static str> {
        self.cadences
            .iter()
            .map(|cadence| cadence.as_str())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostVerbSupport {
    pub verb: HostVerb,
    pub since: ApiVersion,
    pub state: SupportState,
    pub authority: &'static str,
    pub modes: &'static [PluginMode],
    pub owner: &'static str,
}

impl HostVerbSupport {
    pub fn mode_names(&self) -> Vec<&'static str> {
        self.modes.iter().map(|mode| mode.wire_name()).collect()
    }
}

const BOTH_MODES: &[PluginMode] = &[PluginMode::OneShot, PluginMode::Resident];
const RESIDENT_MODE: &[PluginMode] = &[PluginMode::Resident];
const ON_DEMAND_INTERVAL: &[CadenceKind] = &[CadenceKind::OnDemand, CadenceKind::Interval];
const ON_DEMAND: &[CadenceKind] = &[CadenceKind::OnDemand];
const NO_CALLBACKS: &[PluginCallback] = &[];
const RESIDENT_LIFECYCLE: &[PluginCallback] = &[
    PluginCallback::Activate,
    PluginCallback::Render,
    PluginCallback::Deactivate,
];
const PALETTE_CALLBACKS: &[PluginCallback] = &[
    PluginCallback::Activate,
    PluginCallback::OnEvent,
    PluginCallback::Deactivate,
];
const PROVIDER_CALLBACKS: &[PluginCallback] =
    &[PluginCallback::Activate, PluginCallback::Deactivate];

/// Complete current-host extension vocabulary. Consumers MUST derive runtime
/// negotiation and public support output from this table instead of matching
/// the wire enum independently.
pub static HOST_EXTENSION_SUPPORT: &[ExtensionPointSupport] = &[
    ExtensionPointSupport {
        extension_point: ExtensionPoint::WorktreeField,
        since: ApiVersion::new(0, 5, 0),
        state: SupportState::Wired,
        required_capability: Some("surface:rowfield"),
        modes: RESIDENT_MODE,
        cadences: ON_DEMAND,
        callbacks: PALETTE_CALLBACKS,
        owner: "sidebar row fields",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::AppTab,
        since: ApiVersion::new(0, 4, 0),
        state: SupportState::Wired,
        required_capability: Some("surface:app"),
        modes: RESIDENT_MODE,
        cadences: ON_DEMAND,
        callbacks: PALETTE_CALLBACKS,
        owner: "plugin app runtime (dev channel)",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::StatusBarSegment,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Wired,
        required_capability: Some("surface:statusbar"),
        modes: BOTH_MODES,
        cadences: ON_DEMAND_INTERVAL,
        callbacks: RESIDENT_LIFECYCLE,
        owner: "general compositor statusbar runtime",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::PanelSection,
        since: ApiVersion::new(0, 3, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:panel"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "THE-108",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::SidebarTab,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:sidebar"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "THE-107",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::PaletteAction,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Wired,
        required_capability: Some("surface:palette"),
        modes: BOTH_MODES,
        cadences: ON_DEMAND,
        callbacks: PALETTE_CALLBACKS,
        owner: "general compositor palette runtime",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::NotificationSource,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Wired,
        required_capability: Some("surface:notification"),
        modes: BOTH_MODES,
        cadences: ON_DEMAND_INTERVAL,
        callbacks: RESIDENT_LIFECYCLE,
        owner: "general compositor notification runtime",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::HarnessAdapter,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:harness"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "add-agent-harness-seam",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::ProgramAdapter,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:program"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "no accepted runtime owner",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::Theme,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:theme"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "THE-107",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::Automation,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:automation"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "native automation engine; no plugin adapter",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::DataSource,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::SeparateAdapter,
        required_capability: Some("surface:data"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "calendar command-account adapter",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::IssueProvider,
        since: ApiVersion::new(0, 2, 0),
        state: SupportState::Wired,
        required_capability: Some("surface:provider"),
        modes: RESIDENT_MODE,
        cadences: ON_DEMAND,
        callbacks: PROVIDER_CALLBACKS,
        owner: "issue provider bridge",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::CiProvider,
        since: ApiVersion::new(0, 2, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:provider"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "no dynamic CI provider selector",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::ForgeProvider,
        since: ApiVersion::new(0, 2, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:provider"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "no dynamic forge provider selector",
    },
    ExtensionPointSupport {
        extension_point: ExtensionPoint::DebugAdapter,
        since: ApiVersion::new(0, 3, 0),
        state: SupportState::Reserved,
        required_capability: Some("surface:debug"),
        modes: &[],
        cadences: &[],
        callbacks: NO_CALLBACKS,
        owner: "THE-102",
    },
];

/// The recorded adoption decision for a non-UI adapter contribution point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterDecision {
    /// Implemented: the support row is wired and conformance fixtures exist.
    Adopt,
    /// Wire-compatible but negotiated unsupported until an owner lands it.
    Defer,
    /// Scheduled for removal before a stable API commitment.
    Remove,
}

impl AdapterDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Adopt => "adopt",
            Self::Defer => "defer",
            Self::Remove => "remove",
        }
    }
}

/// One adopt/defer/remove record for a non-UI adapter contribution point.
/// Like [`ExtensionPointSupport`] this is host metadata, not a wire type; the
/// committed schema snapshot and the developer guide are generated from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterDisposition {
    pub extension_point: ExtensionPoint,
    pub decision: AdapterDecision,
    pub owner_issue: &'static str,
    pub capability: &'static str,
    pub host_call_scopes: &'static [&'static str],
    pub reason: &'static str,
    pub lifecycle_and_resources: &'static str,
    pub trust_boundary: &'static str,
}

/// Decisions for the non-UI adapter vocabulary. Every non-adopted row MUST
/// have a non-wired [`HOST_EXTENSION_SUPPORT`] row, so negotiation and
/// `plugin check` report it as a typed unsupported rejection.
pub static ADAPTER_DISPOSITIONS: &[AdapterDisposition] = &[
    AdapterDisposition {
        extension_point: ExtensionPoint::Automation,
        decision: AdapterDecision::Defer,
        owner_issue: "THE-200",
        capability: "surface:automation",
        host_call_scopes: &[],
        reason: "The native automation engine owns rule evaluation; a plugin trigger and authority model is not defined.",
        lifecycle_and_resources: "Any rejected contribution refuses the enabled plugin before startup; no adapter callback or adapter-specific resources are created.",
        trust_boundary: "No plugin grants or execution authority are inferred from the contribution.",
    },
    AdapterDisposition {
        extension_point: ExtensionPoint::HarnessAdapter,
        decision: AdapterDecision::Defer,
        owner_issue: "THE-200",
        capability: "surface:harness",
        host_call_scopes: &[],
        reason: "THE-117 established the harness seam, but the runtime registry remains closed to plugins.",
        lifecycle_and_resources: "Any rejected contribution refuses the enabled plugin before startup; no adapter callback or harness/session resources are created.",
        trust_boundary: "Plugin scope checks do not contain native subprocesses; future adapters need an explicit trust policy.",
    },
    AdapterDisposition {
        extension_point: ExtensionPoint::ProgramAdapter,
        decision: AdapterDecision::Defer,
        owner_issue: "THE-200",
        capability: "surface:program",
        host_call_scopes: &[],
        reason: "No plugin-facing program selection or lifecycle contract is defined.",
        lifecycle_and_resources: "Any rejected contribution refuses the enabled plugin before startup; no adapter callback or program process resources are created.",
        trust_boundary: "`surface:program` grants no process-launch authority.",
    },
    AdapterDisposition {
        extension_point: ExtensionPoint::CiProvider,
        decision: AdapterDecision::Defer,
        owner_issue: "THE-200",
        capability: "surface:provider",
        host_call_scopes: &[],
        reason: "The current CI selector is closed and cannot select dynamic plugin providers; the CI adapter has no production construction path.",
        lifecycle_and_resources: "Any rejected contribution refuses the enabled plugin before startup; no provider callback or CI resources are created.",
        trust_boundary: "`surface:provider` grants no network access and does not contain plugin code.",
    },
    AdapterDisposition {
        extension_point: ExtensionPoint::ForgeProvider,
        decision: AdapterDecision::Defer,
        owner_issue: "THE-200",
        capability: "surface:provider",
        host_call_scopes: &[],
        reason: "The current forge selector is closed and cannot select dynamic plugin providers.",
        lifecycle_and_resources: "Any rejected contribution refuses the enabled plugin before startup; no provider callback or forge resources are created.",
        trust_boundary: "`surface:provider` grants no network access and does not contain plugin code.",
    },
];

/// Render rows as a GitHub table padded the way the repository's Markdown
/// formatter pads it, so generated sections survive `treefmt` unchanged.
fn markdown_table(header: &[&str], rows: &[Vec<String>]) -> String {
    let width = |cell: &str| cell.chars().count();
    let mut widths: Vec<usize> = header.iter().map(|cell| width(cell).max(3)).collect();
    for row in rows {
        for (column, cell) in row.iter().enumerate() {
            widths[column] = widths[column].max(width(cell));
        }
    }
    let line = |cells: Vec<String>| {
        let padded = cells
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell}{}", " ".repeat(w - width(cell))))
            .collect::<Vec<_>>();
        format!("| {} |\n", padded.join(" | "))
    };
    let mut out = line(header.iter().map(|cell| cell.to_string()).collect());
    out.push_str(&line(widths.iter().map(|w| "-".repeat(*w)).collect()));
    for row in rows {
        out.push_str(&line(row.clone()));
    }
    out
}

fn list_cell<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    let items = items
        .into_iter()
        .map(|item| item.replace('_', "-"))
        .collect::<Vec<_>>();
    if items.is_empty() {
        "—".to_string()
    } else {
        items.join(", ")
    }
}

/// The developer-guide capability matrix: every wire extension point with its
/// runtime state, the API version that introduced it, and its owner.
pub fn extension_support_markdown() -> String {
    let rows = HOST_EXTENSION_SUPPORT
        .iter()
        .map(|row| {
            vec![
                format!("`{}`", row.extension_point.wire_name()),
                row.state.as_str().replace('_', " "),
                row.required_capability
                    .map_or_else(|| "—".to_string(), |cap| format!("`{cap}`")),
                list_cell(row.mode_names()),
                list_cell(row.cadence_names()),
                row.owner.to_string(),
                row.since.to_string(),
            ]
        })
        .collect::<Vec<_>>();
    markdown_table(
        &[
            "Extension point",
            "State",
            "Required capability",
            "Modes",
            "Cadence",
            "Owner",
            "Since API",
        ],
        &rows,
    )
}

/// The developer-guide adapter disposition table generated from
/// [`ADAPTER_DISPOSITIONS`].
pub fn adapter_disposition_markdown() -> String {
    let rows = ADAPTER_DISPOSITIONS
        .iter()
        .map(|row| {
            vec![
                format!("`{}`", row.extension_point.wire_name()),
                row.decision.as_str().to_string(),
                row.owner_issue.to_string(),
                format!("`{}`", row.capability),
                if row.host_call_scopes.is_empty() {
                    "none".to_string()
                } else {
                    row.host_call_scopes
                        .iter()
                        .map(|scope| format!("`{scope}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                },
                row.reason.to_string(),
                row.lifecycle_and_resources.to_string(),
                row.trust_boundary.to_string(),
            ]
        })
        .collect::<Vec<_>>();
    markdown_table(
        &[
            "Extension point",
            "Decision",
            "Owner issue",
            "Declared capability",
            "Host-call scopes",
            "Reason",
            "Lifecycle and resources",
            "Trust boundary",
        ],
        &rows,
    )
}

/// Complete plugin→host verb contract. `host.call` is resident-only because a
/// one-shot process has no reply channel. `emit` remains wire vocabulary only:
/// no host consumer is exposed, so accepting it would promise an invisible effect.
pub static HOST_VERB_SUPPORT: &[HostVerbSupport] = &[
    HostVerbSupport {
        verb: HostVerb::Register,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Wired,
        authority: "surface:<contribution>",
        modes: BOTH_MODES,
        owner: "plugin runtime",
    },
    HostVerbSupport {
        verb: HostVerb::Subscribe,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Wired,
        authority: "accepted WorktreeField contribution with valid caps",
        modes: RESIDENT_MODE,
        owner: "event bridge",
    },
    HostVerbSupport {
        verb: HostVerb::Update,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Wired,
        authority: "surface:<registered>",
        modes: BOTH_MODES,
        owner: "surface cache",
    },
    HostVerbSupport {
        verb: HostVerb::Invalidate,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Wired,
        authority: "surface:<registered>",
        modes: BOTH_MODES,
        owner: "surface cache",
    },
    HostVerbSupport {
        verb: HostVerb::Io,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Reserved,
        authority: "none",
        modes: &[],
        owner: "THE-162 (no bounded I/O implementation)",
    },
    HostVerbSupport {
        verb: HostVerb::Notify,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Wired,
        authority: "notify:<source>",
        modes: BOTH_MODES,
        owner: "notification bridge",
    },
    HostVerbSupport {
        verb: HostVerb::Emit,
        since: ApiVersion::new(0, 1, 0),
        state: SupportState::Reserved,
        authority: "none",
        modes: &[],
        owner: "THE-162 (no observable plugin event sink)",
    },
    HostVerbSupport {
        verb: HostVerb::StateGet,
        since: ApiVersion::new(0, 2, 0),
        state: SupportState::Wired,
        authority: "state:<plugin>",
        modes: RESIDENT_MODE,
        owner: "namespaced state",
    },
    HostVerbSupport {
        verb: HostVerb::StateSet,
        since: ApiVersion::new(0, 2, 0),
        state: SupportState::Wired,
        authority: "state:<plugin>",
        modes: BOTH_MODES,
        owner: "namespaced state",
    },
    HostVerbSupport {
        verb: HostVerb::HostValue,
        since: ApiVersion::new(0, 2, 0),
        state: SupportState::Reserved,
        authority: "none",
        modes: &[],
        owner: "THE-162 (the host seeds no host values)",
    },
    HostVerbSupport {
        verb: HostVerb::HostCall,
        since: ApiVersion::new(0, 2, 0),
        state: SupportState::Wired,
        authority: "catalog-required control scope",
        modes: RESIDENT_MODE,
        owner: "capability catalog dispatcher",
    },
];

// ----------------------------------------------------------------------------
// Replies (v0.2)
// ----------------------------------------------------------------------------

/// Why a request failed, in a vocabulary both directions share. Provider
/// plugins map these onto the seam's [`ErrorClass`](crate::seam::ErrorClass)
/// (`unsupported` ⇒ the same value a defaulted optional op returns).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorCode {
    Unsupported,
    NotFound,
    Denied,
    Auth,
    RateLimited,
    Timeout,
    Invalid,
    Other,
}

impl std::fmt::Display for RpcErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unsupported => "unsupported",
            Self::NotFound => "not_found",
            Self::Denied => "denied",
            Self::Auth => "auth",
            Self::RateLimited => "rate_limited",
            Self::Timeout => "timeout",
            Self::Invalid => "invalid",
            Self::Other => "other",
        })
    }
}

impl RpcErrorCode {
    /// The seam classification of this code.
    pub fn class(self) -> crate::seam::ErrorClass {
        use crate::seam::ErrorClass as C;
        match self {
            RpcErrorCode::Unsupported => C::Unsupported,
            RpcErrorCode::NotFound => C::NotFound,
            RpcErrorCode::Denied | RpcErrorCode::Auth => C::Auth,
            RpcErrorCode::RateLimited => C::RateLimited,
            RpcErrorCode::Timeout => C::Transient,
            RpcErrorCode::Invalid | RpcErrorCode::Other => C::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct RpcError {
    pub code: RpcErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub data: serde_json::Value,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

impl RpcError {
    pub fn new(code: RpcErrorCode, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
            data: serde_json::Value::Null,
        }
    }
}

/// A reply to an `id`-bearing [`RpcMessage`], either direction. Exactly one
/// of `result` / `error` is set.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct RpcResponse {
    pub id: u64,
    // A present `"result": null` decodes as `Some(Value::Null)` (a successful
    // reply whose value is null), distinct from an absent `result`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_value"
    )]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// Serde's `Option` treats a present JSON `null` as `None`; a JSON-RPC result of
/// `null` is still a result, so a present member always decodes to `Some`.
fn deserialize_present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(Some)
}

impl RpcResponse {
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        RpcResponse {
            id,
            result: Some(result),
            error: None,
        }
    }
    pub fn err(id: u64, error: RpcError) -> Self {
        RpcResponse {
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// One NDJSON line, either direction. A line with `method` is a message
/// (request when it carries `id`, notification otherwise); a line with
/// `result` or `error` is a response. A bare `{"method": …}` still decodes
/// as a v0.1 message.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum Frame {
    Message(RpcMessage),
    Response(RpcResponse),
}

impl Frame {
    /// Decode one NDJSON line.
    ///
    /// A response must carry exactly one of `result` / `error` (a present
    /// `"result": null` counts as a result; `"error": null` is rejected).
    /// Unknown members are ignored by this helper; the host's wire decoder is
    /// stricter. Duplicate known members are rejected by Serde.
    pub fn parse_line(line: &str) -> Result<Frame, serde_json::Error> {
        use serde::de::Error as _;
        let mut deserializer = serde_json::Deserializer::from_str(line);
        let frame = Frame::deserialize(&mut deserializer)?;
        deserializer.end()?;
        let value: serde_json::Value = serde_json::from_str(line)?;
        if let Frame::Response(mut response) = frame {
            let has_result = value.get("result").is_some();
            let has_error = value.get("error").is_some();
            if has_result == has_error {
                return Err(serde_json::Error::custom(
                    "response must carry exactly one of `result` or `error`",
                ));
            }
            if has_result && response.result.is_none() {
                response.result = Some(serde_json::Value::Null);
            }
            if has_error && response.error.is_none() {
                return Err(serde_json::Error::custom(
                    "response `error` must not be null",
                ));
            }
            return Ok(Frame::Response(response));
        }
        Ok(frame)
    }
}

impl PartialEq for RpcMessage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.method == other.method && self.params == other.params
    }
}

/// Host capabilities reachable from plugins via `host.call`, by catalog id —
/// **derived from the catalog** by scope-based authorisation, not a per-row
/// tag: every row with a generic HTTP route that is not admin-scoped, not
/// streaming (the event feed is bridged separately, as `on_event`
/// notifications, and other streams wait on SR-39) and not named in the
/// reasoned [`PLUGIN_EXCLUSIONS`] list. The host runtime dispatches the
/// returned capabilities generically through the same capability→route spine
/// `thegn api call` uses, after checking the plugin's granted scopes against
/// `required_scope`.
///
/// [`PLUGIN_EXCLUSIONS`]: crate::capability::PLUGIN_EXCLUSIONS
pub fn plugin_host_call_caps() -> Vec<&'static str> {
    use crate::capability::{Surface, for_surface};
    for_surface(Surface::Plugin)
        .filter(|c| !c.verb.is_streaming())
        .map(|c| c.id.as_str())
        .collect()
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    #[test]
    fn surface_id_exposes_its_string() {
        assert_eq!(SurfaceId::new("statusbar").as_str(), "statusbar");
    }

    #[test]
    fn current_version_and_panel_section_capability() {
        // The bump is 0.6.0 (transient row values); app, row-field, and panel rendering
        // surfaces map to their capabilities.
        // surface capability beside statusbar — covering the new match arm.
        assert_eq!(API_VERSION, ApiVersion::new(0, 6, 0));
        assert_eq!(
            surface_capability_for(&ExtensionPoint::AppTab),
            Some(Capability::new("surface", "app"))
        );
        assert_eq!(
            surface_capability_for(&ExtensionPoint::PanelSection),
            Some(Capability::new("surface", "panel"))
        );
        assert_eq!(
            surface_capability_for(&ExtensionPoint::WorktreeField),
            Some(Capability::new("surface", "rowfield"))
        );
        // The existing surfaces are unchanged.
        assert_eq!(
            surface_capability_for(&ExtensionPoint::StatusBarSegment),
            Some(Capability::new("surface", "statusbar"))
        );
        // PanelSection round-trips through the wire enum.
        let j = serde_json::to_value(ExtensionPoint::PanelSection).unwrap();
        assert_eq!(j, serde_json::json!("PanelSection"));
        let back: ExtensionPoint = serde_json::from_value(j).unwrap();
        assert_eq!(back, ExtensionPoint::PanelSection);
    }

    #[test]
    fn capability_helpers_and_every_surface_mapping_are_stable() {
        assert_eq!(ApiVersion::new(1, 2, 3).to_string(), "1.2.3");
        assert!(Capability::parse("network").is_none());
        let parsed = Capability::parse("network:api.example.com:443").unwrap();
        assert_eq!(parsed.kind(), "network");
        assert_eq!(parsed.target(), "api.example.com:443");
        assert_eq!(parsed.as_str(), "network:api.example.com:443");
        assert_eq!(parsed.to_string(), "network:api.example.com:443");

        for (point, target) in [
            (ExtensionPoint::AppTab, Some("app")),
            (ExtensionPoint::WorktreeField, Some("rowfield")),
            (ExtensionPoint::StatusBarSegment, Some("statusbar")),
            (ExtensionPoint::PanelSection, Some("panel")),
            (ExtensionPoint::SidebarTab, Some("sidebar")),
            (ExtensionPoint::PaletteAction, Some("palette")),
            (ExtensionPoint::NotificationSource, Some("notification")),
            (ExtensionPoint::IssueProvider, Some("provider")),
            (ExtensionPoint::CiProvider, Some("provider")),
            (ExtensionPoint::ForgeProvider, Some("provider")),
            (ExtensionPoint::HarnessAdapter, Some("harness")),
            (ExtensionPoint::ProgramAdapter, Some("program")),
            (ExtensionPoint::Theme, Some("theme")),
            (ExtensionPoint::Automation, Some("automation")),
            (ExtensionPoint::DataSource, Some("data")),
            (ExtensionPoint::DebugAdapter, Some("debug")),
            (ExtensionPoint::Unknown("future".into()), None),
        ] {
            assert_eq!(
                surface_capability_for(&point)
                    .as_ref()
                    .map(Capability::target),
                target,
                "{}",
                point.wire_name()
            );
        }
    }

    #[test]
    fn plugin_api_errors_have_actionable_diagnostics() {
        let cases = [
            (
                PluginApiError::IncompatibleApi {
                    required: ApiVersion::new(0, 3, 0),
                    got: ApiVersion::new(1, 0, 0),
                },
                "incompatible api: host ApiVersion { major: 0, minor: 3, patch: 0 }, plugin ApiVersion { major: 1, minor: 0, patch: 0 }",
            ),
            (
                PluginApiError::CapabilityDenied {
                    capability: Capability::new("network", "api.example.com"),
                    operation: "io.network".into(),
                },
                "denied: capability \"network:api.example.com\" required for io.network",
            ),
            (
                PluginApiError::UnsupportedExtensionPoint("PanelSection".into()),
                "unsupported extension point: PanelSection",
            ),
            (
                PluginApiError::UnknownExtensionPoint("FutureSurface".into()),
                "unknown extension point: FutureSurface",
            ),
            (
                PluginApiError::UndeclaredContribution("extra".into()),
                "contribution was not negotiated: extra",
            ),
            (
                PluginApiError::ContributionTypeMismatch {
                    id: "seg".into(),
                    declared: "StatusBarSegment".into(),
                    registered: "PaletteAction".into(),
                },
                "contribution seg registered as PaletteAction, negotiated as StatusBarSegment",
            ),
            (
                PluginApiError::ContributionChanged("seg".into()),
                "registered contribution differs from negotiated declaration: seg",
            ),
            (
                PluginApiError::UnsupportedIo("network".into()),
                "I/O scheme is unsupported: network",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn v0_2_view_json_still_decodes_into_a_single_line() {
        // A v0.2 wire view — only `spans`, role styling, no `slot`/`rows` — must
        // decode unchanged (an older plugin never sends the new fields).
        let v: View =
            serde_json::from_str(r#"{"spans":[{"text":"main","role":"Accent"}]}"#).unwrap();
        assert!(v.rows.is_empty(), "no multi-row content");
        assert_eq!(v.spans.len(), 1);
        assert_eq!(v.spans[0].slot, None, "no slot on a v0.2 span");
        assert_eq!(v.text_content(), "main");
        assert_eq!(v.effective_rows(), vec![v.spans.clone()]);
    }

    #[test]
    fn single_line_view_serializes_identically_to_v0_2() {
        // `skip_serializing_if` keeps a role-only single-line view byte-identical
        // on the wire: no `rows`, no `slot` keys, so an older host sees exactly
        // what it saw before the bump.
        let v = View::line([Span::styled("x", StyleRole::Accent)]);
        let j = serde_json::to_value(&v).unwrap();
        assert_eq!(
            j,
            serde_json::json!({"spans":[{"text":"x","role":"Accent"}]})
        );
        assert!(j.get("rows").is_none());
        assert!(j["spans"][0].get("slot").is_none());
    }

    #[test]
    fn v0_3_multi_row_and_slot_round_trip() {
        let v = View::multi([
            vec![Span::slotted("head", StyleRole::Accent, "accent")],
            vec![Span::styled("body", StyleRole::Default)],
        ]);
        // The first row is mirrored into `spans` for a v0.2 host.
        assert_eq!(
            v.spans,
            vec![Span::slotted("head", StyleRole::Accent, "accent")]
        );
        assert_eq!(v.effective_rows().len(), 2);
        assert_eq!(v.text_content(), "head\nbody");
        // Full round-trip through JSON preserves rows + slot.
        let j = serde_json::to_string(&v).unwrap();
        let back: View = serde_json::from_str(&j).unwrap();
        assert_eq!(back, v);
        assert_eq!(back.rows[0][0].slot.as_deref(), Some("accent"));
    }

    #[test]
    fn unknown_slot_name_is_kept_not_rejected() {
        // A slot the host does not know is not a decode error — the host falls
        // back to the role at render time; the wire keeps the name and the role.
        let s: Span =
            serde_json::from_str(r#"{"text":"x","role":"Warning","slot":"nonexistent"}"#).unwrap();
        assert_eq!(s.slot.as_deref(), Some("nonexistent"));
        assert_eq!(s.role, StyleRole::Warning);
    }

    #[test]
    fn response_line_decodes() {
        let f = Frame::parse_line(r#"{"id":7,"result":{"ok":true}}"#).unwrap();
        match f {
            Frame::Response(r) => {
                assert_eq!(r.id, 7);
                assert_eq!(r.result, Some(serde_json::json!({"ok": true})));
                assert!(r.error.is_none());
            }
            other => panic!("{other:?}"),
        }
        let f =
            Frame::parse_line(r#"{"id":8,"error":{"code":"unsupported","message":"no ci.logs"}}"#)
                .unwrap();
        match f {
            Frame::Response(r) => {
                let e = r.error.unwrap();
                assert_eq!(e.code, RpcErrorCode::Unsupported);
                assert_eq!(e.code.class(), crate::seam::ErrorClass::Unsupported);
                assert_eq!(e.data, serde_json::Value::Null);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn response_line_requires_exactly_one_of_result_or_error() {
        for line in [
            r#"{"id":1}"#,
            r#"{"id":1,"result":1,"error":{"code":"unsupported","message":"x"}}"#,
            r#"{"id":1,"result":null,"error":{"code":"unsupported","message":"x"}}"#,
            r#"{"id":1,"error":null}"#,
            r#"{"id":1,"id":2,"result":true}"#,
            r#"{"id":2,"result":1,"result":true}"#,
        ] {
            assert!(Frame::parse_line(line).is_err(), "{line} must be rejected");
        }
        let null_result = Frame::parse_line(r#"{"id":2,"result":null}"#).unwrap();
        assert!(matches!(
            null_result,
            Frame::Response(ref r)
                if r.id == 2 && r.result == Some(serde_json::Value::Null) && r.error.is_none()
        ));
    }

    #[test]
    fn legacy_message_line_decodes() {
        let f = Frame::parse_line(r#"{"method":"manifest"}"#).unwrap();
        match f {
            Frame::Message(m) => {
                assert_eq!(m.method, "manifest");
                assert!(m.id.is_none());
                assert_eq!(m.params, serde_json::Value::Null);
            }
            other => panic!("{other:?}"),
        }
        // A request (with id) is still a message, not a response.
        let f = Frame::parse_line(r#"{"id":1,"method":"state.get","params":{"key":"k"}}"#).unwrap();
        assert!(matches!(f, Frame::Message(ref m) if m.id == Some(1)));
        assert!(Frame::parse_line("not json").is_err());
    }

    #[test]
    fn responses_serialize_minimally_and_round_trip() {
        let ok = RpcResponse::ok(1, serde_json::json!([1, 2]));
        assert_eq!(
            serde_json::to_string(&ok).unwrap(),
            r#"{"id":1,"result":[1,2]}"#
        );
        let err = RpcResponse::err(2, RpcError::new(RpcErrorCode::Denied, "no scope"));
        let j = serde_json::to_string(&err).unwrap();
        assert_eq!(
            j,
            r#"{"id":2,"error":{"code":"denied","message":"no scope"}}"#
        );
        let back = Frame::parse_line(&j).unwrap();
        assert_eq!(back, Frame::Response(err));
        let null_ok = RpcResponse::ok(2, serde_json::Value::Null);
        let j = serde_json::to_string(&null_ok).unwrap();
        assert_eq!(j, r#"{"id":2,"result":null}"#);
        assert_eq!(Frame::parse_line(&j).unwrap(), Frame::Response(null_ok));
        let msg = RpcMessage::request(3, HostVerb::HostCall, serde_json::json!({"cap": "me"}));
        let j = serde_json::to_string(&msg).unwrap();
        assert!(j.contains(r#""method":"host.call""#));
        assert_eq!(Frame::parse_line(&j).unwrap(), Frame::Message(msg));
    }

    #[test]
    fn null_result_response_round_trips_as_a_result() {
        // `RpcResponse::ok(id, Null)` (e.g. a successful verb with no value)
        // serializes as `"result":null`; decoding it must keep the result arm
        // instead of producing a reply with neither result nor error.
        let ok = RpcResponse::ok(4, serde_json::Value::Null);
        let j = serde_json::to_string(&ok).unwrap();
        assert_eq!(j, r#"{"id":4,"result":null}"#);
        let back: RpcResponse = serde_json::from_str(&j).unwrap();
        assert_eq!(back, ok);
        assert_eq!(Frame::parse_line(&j).unwrap(), Frame::Response(ok));
        // An absent result stays absent.
        let err: RpcResponse =
            serde_json::from_str(r#"{"id":5,"error":{"code":"other","message":"x"}}"#).unwrap();
        assert_eq!(err.result, None);
    }

    #[test]
    fn every_error_code_classifies() {
        for c in [
            RpcErrorCode::Unsupported,
            RpcErrorCode::NotFound,
            RpcErrorCode::Denied,
            RpcErrorCode::Auth,
            RpcErrorCode::RateLimited,
            RpcErrorCode::Timeout,
            RpcErrorCode::Invalid,
            RpcErrorCode::Other,
        ] {
            let _ = c.class(); // best-effort: test smoke: this path must not panic
            let j = serde_json::to_string(&c).unwrap();
            let back: RpcErrorCode = serde_json::from_str(&j).unwrap();
            assert_eq!(back, c);
        }
    }

    fn config_with_plugin_api(api_literal: &str) -> String {
        format!(
            r#"
[[plugins]]
id = "schema-fixture"
name = "Schema fixture"
version = "1.0.0"
api = {api_literal}
command = ["never-run-schema-fixture"]
enabled = false
"#
        )
    }

    #[test]
    fn api_version_schema_matches_unchanged_string_wire_format() {
        let schema = schemars::schema_for!(ApiVersion);
        assert_eq!(
            <ApiVersion as schemars::JsonSchema>::schema_name(),
            "ApiVersion"
        );
        let schema = schema.to_value();
        assert_eq!(schema["type"], "string");
        assert!(schema.get("properties").is_none());
        let version = ApiVersion::new(1, 2, 3);
        let encoded = serde_json::to_string(&version).unwrap();
        assert_eq!(encoded, r#""1.2.3""#);
        assert_eq!(
            serde_json::from_str::<ApiVersion>(&encoded).unwrap(),
            version
        );
    }

    #[test]
    fn valid_plugin_api_passes_actual_config_validation() {
        for spelling in ["1.2.3", "01.002.0003", "+1.+2.+3"] {
            let source = config_with_plugin_api(&format!("{spelling:?}"));
            let config: crate::config::Config = toml::from_str(&source).unwrap();
            assert_eq!(config.plugins[0].manifest.api, ApiVersion::new(1, 2, 3));
            assert!(crate::config_validate::validate_str(&source).is_empty());
            let value = serde_json::to_value(&config).unwrap();
            assert_eq!(value["plugins"][0]["api"], "1.2.3");
            assert!(crate::config_validate::validate_config_schema_value(&value).is_empty());
        }
    }

    #[test]
    fn malformed_plugin_api_remains_rejected_by_wire_and_config_validation() {
        for api in ["", "1.2", "1.2.3.4", "x.2.3", "-1.2.3", "4294967296.2.3"] {
            let literal = format!("{api:?}");
            assert!(serde_json::from_str::<ApiVersion>(&literal).is_err());
            let source = config_with_plugin_api(&literal);
            assert!(toml::from_str::<crate::config::Config>(&source).is_err());
            assert!(!crate::config_validate::validate_str(&source).is_empty());
        }
        let source = config_with_plugin_api(r#""1.2.3""#);
        let config: crate::config::Config = toml::from_str(&source).unwrap();
        for wrong_shape in [
            serde_json::Value::Null,
            serde_json::json!(123),
            serde_json::json!({"major": 1, "minor": 2, "patch": 3}),
        ] {
            assert!(serde_json::from_value::<ApiVersion>(wrong_shape.clone()).is_err());
            let mut value = serde_json::to_value(&config).unwrap();
            value["plugins"][0]["api"] = wrong_shape;
            assert!(!crate::config_validate::validate_config_schema_value(&value).is_empty());
        }
        for literal in ["123", "{ major = 1, minor = 2, patch = 3 }"] {
            let source = config_with_plugin_api(literal);
            assert!(toml::from_str::<crate::config::Config>(&source).is_err());
            assert!(!crate::config_validate::validate_str(&source).is_empty());
        }
    }

    #[test]
    fn minimal_plugin_spec_parses_with_defaults() {
        let spec: PluginSpec = toml::from_str(
            r#"
id = "hello"
name = "Hello"
version = "0.1.0"
api = "0.2.0"
command = ["sh", "hello.sh"]
"#,
        )
        .unwrap();
        assert_eq!(spec.manifest.id.as_str(), "hello");
        assert_eq!(spec.command, ["sh", "hello.sh"]);
        assert_eq!(spec.mode, PluginMode::OneShot);
        assert!(spec.enabled);
        assert!(spec.scopes.is_empty());
        assert_eq!(spec.timeout_secs, 30);
        assert!(spec.cwd.is_empty() && spec.env.is_empty());
        assert!(!spec.scope_set().allows(crate::control::Scope::Read));
        // Round trip keeps the flattened manifest fields at the top level.
        let v = serde_json::to_value(&spec).unwrap();
        assert_eq!(v["id"], "hello");
        assert_eq!(v["command"][0], "sh");
        let back: PluginSpec = serde_json::from_value(v).unwrap();
        assert_eq!(back, spec);
    }

    #[test]
    fn malformed_api_versions_fail_instead_of_negotiating_as_zero() {
        for api in ["not-a-version", "0.3", "0.3.0.1", "0.three.0"] {
            let source = format!(
                r#"
id = "bad-version"
name = "Bad version"
version = "1.0.0"
api = "{api}"
command = ["true"]
"#
            );
            let error = toml::from_str::<PluginSpec>(&source).unwrap_err();
            assert!(
                error.to_string().contains("plugin API version"),
                "{api}: {error}"
            );
        }
    }

    #[test]
    fn a_plugin_manifest_with_an_unknown_scope_is_refused_not_emptied() {
        let error = toml::from_str::<PluginSpec>(
            r#"
id = "p"
name = "P"
version = "1"
api = "0.2.0"
command = ["p"]
scopes = ["read", "wirte"]
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown scope"), "{error}");
    }

    #[test]
    fn plugin_spec_scopes_use_the_token_lattice() {
        let spec: PluginSpec = toml::from_str(
            r#"
id = "p"
name = "P"
version = "1"
api = "0.2.0"
command = ["p"]
scopes = ["read", "git"]
mode = "resident"
timeout_secs = 5
"#,
        )
        .unwrap();
        let set = spec.scope_set();
        assert!(set.allows(crate::control::Scope::Read));
        assert!(set.allows(crate::control::Scope::Git));
        assert!(!set.allows(crate::control::Scope::Write));
        assert_eq!(spec.mode, PluginMode::Resident);
        assert_eq!(spec.timeout_secs, 5);
    }

    #[test]
    fn unknown_extension_point_still_negotiates_only_that_contribution() {
        let m: PluginManifest = serde_json::from_value(serde_json::json!({
            "id": "x", "name": "X", "version": "1", "api": "0.2.0",
            "contributions": [
                {"id": "a", "extension_point": "StatusBarSegment", "label": "A"},
                {"id": "b", "extension_point": "HologramTab", "label": "B"}
            ]
        }))
        .unwrap();
        assert_eq!(
            m.contributions[1].extension_point,
            ExtensionPoint::Unknown("HologramTab".into())
        );
        assert_eq!(m.contributions[1].caps, serde_json::Value::Null);
        assert!(m.contributions[1].chord.is_none());
        let host = HostContract::new(API_VERSION)
            .with_extension_points([ExtensionPoint::StatusBarSegment]);
        let neg = host.negotiate(&m).unwrap();
        assert_eq!(neg.accepted_contributions.len(), 1);
        assert_eq!(neg.unsupported_contributions.len(), 1);
        assert_eq!(neg.unsupported_contributions[0].id.as_str(), "b");
    }

    #[test]
    fn event_kinds_keep_unknown_names() {
        let k: EventKind = serde_json::from_str(r#""Timer""#).unwrap();
        assert_eq!(k, EventKind::Timer);
        let k: EventKind = serde_json::from_str(r#""SomethingNew""#).unwrap();
        assert_eq!(k, EventKind::Custom("SomethingNew".into()));
        assert_eq!(
            serde_json::to_string(&EventKind::Action).unwrap(),
            r#""Action""#
        );
    }

    #[test]
    fn callback_notifications_and_events_round_trip() {
        for (callback, method) in [
            (PluginCallback::Activate, "activate"),
            (PluginCallback::OnEvent, "on_event"),
            (PluginCallback::Render, "render"),
            (PluginCallback::Deactivate, "deactivate"),
        ] {
            let message = RpcMessage::notification(callback, serde_json::json!({"key": method}));
            assert_eq!(message.id, None);
            assert_eq!(message.method(), Some(method));
            let encoded = serde_json::to_string(&message).unwrap();
            assert_eq!(
                Frame::parse_line(&encoded).unwrap(),
                Frame::Message(message)
            );
        }

        let event = Event::new(
            EventKind::WorktreeChanged,
            serde_json::json!({"path": "/work", "branch": "feature"}),
        );
        assert_eq!(event.kind, EventKind::WorktreeChanged);
        assert_eq!(event.payload["branch"], "feature");
    }

    #[test]
    fn host_verb_method_names_round_trip() {
        let mut seen = std::collections::HashSet::new();
        for v in HostVerb::ALL {
            assert!(seen.insert(v.method_name()), "duplicate {:?}", v);
        }
        assert_eq!(HostVerb::HostCall.method_name(), "host.call");
        assert_eq!(HostVerb::ALL.len(), 11);
    }

    #[test]
    fn plugin_host_calls_cover_catalog() {
        use crate::capability::{Surface, coverage_problems, for_surface};
        // `host.call` reaches every non-streaming plugin row; the
        // resident-plugin feed bridge delivers streaming rows as `on_event`.
        let mut implemented = plugin_host_call_caps();
        implemented.extend(
            for_surface(Surface::Plugin)
                .filter(|c| c.verb.is_streaming())
                .map(|c| c.id.as_str()),
        );
        let problems = coverage_problems(Surface::Plugin, &implemented);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn plugin_host_call_caps_excludes_streams_and_admin() {
        // The event feed streams — it is bridged, not host-called.
        let set = plugin_host_call_caps();
        assert!(
            !set.contains(&"events.subscribe"),
            "feed is not a host.call"
        );
        assert!(set.contains(&"sessions.list"));
        assert!(set.contains(&"git.commit"));
        assert!(set.contains(&"tools.run"));
        // THE-3965: reachability follows the route and the scope, not a tag.
        for read_only in [
            "views.get",
            "actions.list",
            "actions.invoke",
            "hello",
            "ci.runs",
            "git.diff",
        ] {
            assert!(set.contains(&read_only), "{read_only} is plugin-callable");
        }
        assert!(!set.contains(&"views.subscribe"), "streams wait on SR-39");
        for excluded in [
            "daemon.shutdown",
            "pairings.issue",
            "pairings.list",
            "pairings.revoke",
            "pairings.approve",
            "auth.ws_ticket",
        ] {
            assert!(
                !set.contains(&excluded),
                "{excluded} is a reasoned exclusion"
            );
        }
        assert!(!set.contains(&"workers.approve"));
        assert!(
            !set.contains(&"merge.add"),
            "merge.add is denied to plugins"
        );
        for local_only in ["launch.preset", "containers.list", "containers.control"] {
            assert!(
                !set.contains(&local_only),
                "{local_only} has no generic control route and must not be advertised to plugins"
            );
        }
        // No admin row reaches the plugin surface (pinned in the catalog too).
        for cap in &set {
            let c = crate::capability::lookup(cap).unwrap();
            assert_ne!(
                crate::control::required_scope(c.verb),
                crate::control::Scope::Admin,
                "{cap} is admin-scoped but plugin-callable"
            );
        }
    }

    fn runtime_contribution(
        id: &str,
        point: ExtensionPoint,
        surface: Option<&str>,
    ) -> Contribution {
        Contribution {
            id: ContributionId::new(id),
            extension_point: point,
            label: id.into(),
            surface: surface.map(SurfaceId::new),
            cadence: CadenceHint::OnDemand,
            metadata: Default::default(),
            caps: serde_json::Value::Null,
            chord: None,
        }
    }

    #[test]
    fn runtime_registration_is_bound_to_the_negotiated_contribution_and_grant() {
        let plugin = PluginId::new("runtime-test");
        let declared = runtime_contribution(
            "primary",
            ExtensionPoint::StatusBarSegment,
            Some("runtime-test.primary"),
        );
        let manifest = NegotiatedManifest {
            api: API_VERSION,
            granted: [Capability::new("surface", "statusbar")]
                .into_iter()
                .collect(),
            accepted_contributions: vec![declared.clone()],
            supported_extension_points: [
                ExtensionPoint::StatusBarSegment,
                ExtensionPoint::PaletteAction,
            ]
            .into_iter()
            .collect(),
            ..NegotiatedManifest::default()
        };
        let mut runtime = PluginRuntime::new(manifest);
        assert_eq!(runtime.register(plugin.clone(), declared.clone()), Ok(()));
        let registered = runtime.registered_contributions.clone();
        let audit_len = runtime.audit_log().len();
        assert_eq!(runtime.register(plugin.clone(), declared), Ok(()));
        assert_eq!(runtime.registered_contributions, registered);
        assert_eq!(runtime.audit_log().len(), audit_len);
        assert_eq!(
            runtime.register(
                plugin.clone(),
                runtime_contribution(
                    "undeclared",
                    ExtensionPoint::StatusBarSegment,
                    Some("runtime-test.undeclared"),
                ),
            ),
            Err(PluginApiError::UndeclaredContribution("undeclared".into()))
        );
        assert!(matches!(
            runtime.register(
                plugin.clone(),
                runtime_contribution(
                    "primary",
                    ExtensionPoint::PaletteAction,
                    Some("runtime-test.primary"),
                ),
            ),
            Err(PluginApiError::ContributionTypeMismatch { .. })
        ));
        assert_eq!(
            runtime.register(
                plugin.clone(),
                runtime_contribution(
                    "primary",
                    ExtensionPoint::StatusBarSegment,
                    Some("runtime-test.expanded"),
                ),
            ),
            Err(PluginApiError::ContributionChanged("primary".into()))
        );
        assert_eq!(runtime.audit_log().len(), 1);
        assert_eq!(runtime.audit_log()[0].decision, AuditDecision::Granted);

        let missing_grant = NegotiatedManifest {
            api: API_VERSION,
            accepted_contributions: vec![runtime_contribution(
                "denied",
                ExtensionPoint::StatusBarSegment,
                Some("runtime-test.denied"),
            )],
            supported_extension_points: [ExtensionPoint::StatusBarSegment].into_iter().collect(),
            ..NegotiatedManifest::default()
        };
        let mut denied_runtime = PluginRuntime::new(missing_grant);
        assert!(matches!(
            denied_runtime.register(
                plugin,
                runtime_contribution(
                    "denied",
                    ExtensionPoint::StatusBarSegment,
                    Some("runtime-test.denied"),
                ),
            ),
            Err(PluginApiError::CapabilityDenied { .. })
        ));
        assert_eq!(
            denied_runtime
                .audit_log()
                .last()
                .map(|entry| entry.decision),
            Some(AuditDecision::Denied)
        );
    }

    #[test]
    fn runtime_enforces_capabilities_and_records_all_plugin_interactions() {
        let plugin = PluginId::new("runtime-test");
        let primary_surface = SurfaceId::new("runtime-test.primary");
        let manifest = NegotiatedManifest {
            api: API_VERSION,
            granted: [
                Capability::new("surface", "statusbar"),
                Capability::new("network", "api.example.com"),
                Capability::new("run", "git"),
                Capability::new("notify", "build"),
                Capability::new("state", plugin.as_str()),
            ]
            .into_iter()
            .collect(),
            accepted_contributions: vec![runtime_contribution(
                "primary",
                ExtensionPoint::StatusBarSegment,
                Some("runtime-test.primary"),
            )],
            supported_extension_points: [ExtensionPoint::StatusBarSegment].into_iter().collect(),
            ..NegotiatedManifest::default()
        };
        let mut runtime = PluginRuntime::new(manifest)
            .with_host_value("theme", serde_json::json!({"name": "dark"}));

        assert_eq!(
            runtime.host_value(plugin.clone(), "theme").unwrap(),
            Some(serde_json::json!({"name": "dark"}))
        );
        assert_eq!(runtime.host_value(plugin.clone(), "missing").unwrap(), None);

        let primary = runtime_contribution(
            "primary",
            ExtensionPoint::StatusBarSegment,
            Some("runtime-test.primary"),
        );
        runtime.register(plugin.clone(), primary.clone()).unwrap();
        assert_eq!(runtime.register(plugin.clone(), primary), Ok(()));

        assert!(runtime.is_dirty(&primary_surface));
        let first = View::line([Span::styled("ready", StyleRole::Accent)]);
        assert!(
            runtime
                .update(plugin.clone(), primary_surface.clone(), first.clone())
                .unwrap()
                .changed
        );
        assert!(!runtime.is_dirty(&primary_surface));
        assert_eq!(runtime.view(&primary_surface), Some(&first));
        assert!(
            !runtime
                .update(plugin.clone(), primary_surface.clone(), first)
                .unwrap()
                .changed
        );
        runtime
            .invalidate(plugin.clone(), primary_surface.clone())
            .unwrap();
        assert!(runtime.is_dirty(&primary_surface));

        let secondary_surface = SurfaceId::new("runtime-test.secondary");
        assert_eq!(
            runtime.register(
                plugin.clone(),
                runtime_contribution(
                    "secondary",
                    ExtensionPoint::StatusBarSegment,
                    Some("runtime-test.secondary"),
                ),
            ),
            Err(PluginApiError::UndeclaredContribution("secondary".into()))
        );
        assert!(
            runtime
                .update(
                    plugin.clone(),
                    secondary_surface,
                    View::line([Span::styled("secondary", StyleRole::Default)]),
                )
                .is_err()
        );

        let unsupported = runtime
            .register(
                plugin.clone(),
                runtime_contribution("sidebar", ExtensionPoint::SidebarTab, Some("sidebar")),
            )
            .unwrap_err();
        assert_eq!(
            unsupported,
            PluginApiError::UnsupportedExtensionPoint("SidebarTab".into())
        );

        let unknown_surface = SurfaceId::new("runtime-test.unknown");
        let denied_update = match runtime.update(
            plugin.clone(),
            unknown_surface.clone(),
            View::line([Span::styled("denied", StyleRole::Error)]),
        ) {
            Err(error) => error,
            Ok(_) => panic!("an unregistered surface must be denied"),
        };
        assert_eq!(
            denied_update,
            PluginApiError::CapabilityDenied {
                capability: Capability::new("surface", "unknown"),
                operation: "update".into(),
            }
        );
        assert!(runtime.invalidate(plugin.clone(), unknown_surface).is_err());

        runtime
            .subscribe(plugin.clone(), EventKind::FocusChanged)
            .unwrap();
        runtime
            .subscribe(plugin.clone(), EventKind::FocusChanged)
            .unwrap();
        assert_eq!(runtime.subscriptions().len(), 1);

        let event = Event::new(EventKind::Action, serde_json::json!({"id": "build"}));
        runtime.emit(plugin.clone(), event.clone()).unwrap();
        assert_eq!(runtime.events(), &[event]);

        let audit_entries_before_io = runtime.audit_log().len();
        let network = IoRequest::network(
            "POST",
            "https://user@api.example.com:8443/v1/jobs?wait=true",
        );
        assert_eq!(network.payload, serde_json::json!({"method": "POST"}));
        assert_eq!(
            network.required_capability(),
            Capability::new("network", "api.example.com")
        );
        assert_eq!(
            runtime.io(plugin.clone(), network),
            Err(PluginApiError::UnsupportedIo("network".into()))
        );

        let run = IoRequest::run("git", ["status", "--short"]);
        assert_eq!(
            run.payload,
            serde_json::json!({"args": ["status", "--short"]})
        );
        assert_eq!(run.required_capability(), Capability::new("run", "git"));
        assert_eq!(
            runtime.io(plugin.clone(), run),
            Err(PluginApiError::UnsupportedIo("run".into()))
        );

        let unsupported_io = runtime
            .io(
                plugin.clone(),
                IoRequest {
                    scheme: "file".into(),
                    target: "/etc/shadow".into(),
                    payload: serde_json::Value::Null,
                },
            )
            .unwrap_err();
        assert_eq!(unsupported_io, PluginApiError::UnsupportedIo("file".into()));
        assert_eq!(
            runtime.audit_log().len(),
            audit_entries_before_io,
            "reserved I/O must not be recorded as an authorized operation"
        );

        let alert = Alert::new("build", "completed");
        assert_eq!(alert.message, "completed");
        runtime.notify(plugin.clone(), alert).unwrap();
        assert!(
            runtime
                .notify(plugin.clone(), Alert::new("security", "denied"))
                .is_err()
        );

        runtime
            .state_set(plugin.clone(), "count", serde_json::json!(2))
            .unwrap();
        assert_eq!(
            runtime.state_get(plugin.clone(), "count").unwrap(),
            Some(serde_json::json!(2))
        );
        assert_eq!(runtime.state_get(plugin.clone(), "missing").unwrap(), None);
        assert!(
            runtime
                .state_get(PluginId::new("other-plugin"), "count")
                .is_err()
        );

        runtime.record_host_call_decision(
            plugin.clone(),
            "sessions.list",
            AuditDecision::Granted,
            None,
        );
        runtime.record_host_call_decision(
            plugin.clone(),
            "sessions.kill",
            AuditDecision::Denied,
            None,
        );

        let audit = runtime.audit_log();
        assert!(
            audit
                .iter()
                .all(|entry| !entry.operation.starts_with("io.")),
            "unsupported I/O must not create an audit entry: {audit:?}"
        );
        assert!(audit.iter().any(|entry| {
            entry.capability == Capability::new("host", "sessions.kill")
                && entry.operation == "host.call"
                && entry.decision == AuditDecision::Denied
        }));
    }

    #[test]
    fn audit_events_have_wall_clock_timestamps_and_increasing_sequences() {
        let plugin = PluginId::new("timestamp-test");
        let manifest = NegotiatedManifest {
            granted: [Capability::new("state", plugin.as_str())]
                .into_iter()
                .collect(),
            ..NegotiatedManifest::default()
        };
        let mut runtime = PluginRuntime::new(manifest);
        let before = crate::util::now_ms();
        runtime
            .state_set(plugin.clone(), "key", serde_json::Value::Null)
            .unwrap();
        runtime.record_host_call_decision(plugin, "sessions.list", AuditDecision::Granted, None);
        let after = crate::util::now_ms();

        let audit = runtime.audit_log();
        assert_eq!(audit.len(), 2);
        assert_eq!(runtime.audit_expired(), 0);
        for entry in audit {
            assert!(entry.timestamp_ms >= u64::try_from(before).unwrap());
            assert!(entry.timestamp_ms <= u64::try_from(after).unwrap());
        }
        assert!(audit[0].seq < audit[1].seq);
    }

    #[test]
    fn audit_outcome_attaches_to_the_granted_host_call_entry_once() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        runtime.record_host_call_decision(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Granted,
            None,
        );
        let (generation, seq) = (runtime.generation(), runtime.last_audit_seq());
        assert_eq!(runtime.audit_log()[0].outcome, None);

        assert!(runtime.record_host_call_outcome(generation, seq, AuditOutcome::Succeeded));
        assert_eq!(
            runtime.audit_log()[0].outcome,
            Some(AuditOutcome::Succeeded)
        );
        assert!(!runtime.record_host_call_outcome(
            generation,
            seq,
            AuditOutcome::Failed(RpcErrorCode::Other),
        ));
        assert_eq!(
            runtime.audit_log()[0].outcome,
            Some(AuditOutcome::Succeeded)
        );
    }

    #[test]
    fn audit_outcome_refuses_denied_foreign_stale_and_evicted_entries() {
        let mut denied = PluginRuntime::new(NegotiatedManifest::default());
        denied.record_host_call_decision(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Denied,
            None,
        );
        let denied_seq = denied.last_audit_seq();
        assert!(!denied.record_host_call_outcome(0, denied_seq, AuditOutcome::Succeeded));
        assert_eq!(denied.audit_log()[0].outcome, None);

        let plugin = PluginId::new("p");
        let manifest = NegotiatedManifest {
            granted: [Capability::new("state", plugin.as_str())]
                .into_iter()
                .collect(),
            ..NegotiatedManifest::default()
        };
        let mut foreign = PluginRuntime::new(manifest);
        foreign
            .state_set(plugin.clone(), "key", serde_json::Value::Null)
            .unwrap();
        let foreign_seq = foreign.last_audit_seq();
        assert!(!foreign.record_host_call_outcome(0, foreign_seq, AuditOutcome::Succeeded));
        assert_eq!(foreign.audit_log()[0].outcome, None);

        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        runtime.record_host_call_decision(
            plugin.clone(),
            "sessions.list",
            AuditDecision::Granted,
            None,
        );
        let seq = runtime.last_audit_seq();
        assert!(!runtime.record_host_call_outcome(1, seq, AuditOutcome::Succeeded));
        assert!(!runtime.record_host_call_outcome(0, seq + 1000, AuditOutcome::Succeeded));

        for _ in 0..MAX_AUDIT_ENTRIES {
            runtime.record_host_call_decision(
                plugin.clone(),
                "sessions.list",
                AuditDecision::Granted,
                None,
            );
        }
        assert!(!runtime.record_host_call_outcome(0, seq, AuditOutcome::Succeeded));
    }

    #[test]
    fn audit_outcome_follows_the_entry_generation_not_the_current_one() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        runtime.record_host_call_decision(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Granted,
            None,
        );
        let seq = runtime.last_audit_seq();
        assert_eq!(runtime.generation(), 0);
        assert_eq!(runtime.begin_generation(), 1);

        assert!(runtime.record_host_call_outcome(0, seq, AuditOutcome::Succeeded));
        runtime.record_host_call_decision(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Granted,
            None,
        );
        let next_seq = runtime.last_audit_seq();
        assert!(!runtime.record_host_call_outcome(0, next_seq, AuditOutcome::Succeeded));
        assert!(runtime.record_host_call_outcome(1, next_seq, AuditOutcome::Succeeded));
    }

    #[test]
    fn audit_records_target_classes_from_real_runtime_operations() {
        let plugin = PluginId::new("target-class-test");
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        assert!(
            runtime
                .update(plugin.clone(), SurfaceId::new("surface"), View::line([]),)
                .is_err()
        );
        assert!(
            runtime
                .state_set(plugin.clone(), "key", serde_json::Value::Null)
                .is_err()
        );
        assert!(
            runtime
                .notify(plugin.clone(), Alert::new("", "message"))
                .is_err()
        );
        assert!(
            runtime
                .notify(plugin.clone(), Alert::new("src", "message"))
                .is_err()
        );
        for req in [
            IoRequest::network("GET", "https://example.com"),
            IoRequest::run("git", ["status"]),
            IoRequest {
                scheme: "file".into(),
                target: "/tmp/example".into(),
                payload: serde_json::Value::Null,
            },
        ] {
            assert!(matches!(
                runtime.io(plugin.clone(), req),
                Err(PluginApiError::UnsupportedIo(_))
            ));
        }
        runtime.record_host_call_decision(plugin, "sessions.list", AuditDecision::Granted, None);

        let classes: Vec<_> = runtime
            .audit_log()
            .iter()
            .map(|entry| entry.target_class)
            .collect();
        assert_eq!(
            classes,
            vec![
                AuditTargetClass::Surface,
                AuditTargetClass::State,
                AuditTargetClass::Unknown,
                AuditTargetClass::Notify,
                AuditTargetClass::Host,
            ]
        );
        assert!(
            runtime
                .audit_log()
                .iter()
                .all(|entry| entry.target.is_none())
        );
    }

    #[test]
    fn audit_entries_capture_runtime_generation_and_bound_host_targets() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        let plugin = PluginId::new("generation-test");
        runtime.record_host_call_decision(
            plugin.clone(),
            "merge.add",
            AuditDecision::Granted,
            Some("wt-a"),
        );
        assert_eq!(runtime.begin_generation(), 1);
        runtime.record_host_call_decision(plugin, "sessions.list", AuditDecision::Granted, None);

        let audit = runtime.audit_log();
        assert_eq!(runtime.generation(), 1);
        assert_eq!(audit[0].generation, 0);
        assert_eq!(audit[0].target.as_deref(), Some("wt-a"));
        assert_eq!(audit[1].generation, 1);
        assert_eq!(audit[1].target, None);

        let mut capped = PluginRuntime::new(NegotiatedManifest::default());
        let long_target = "w".repeat(10_240);
        capped.record_host_call_decision(
            PluginId::new("bounded-target"),
            "merge.add",
            AuditDecision::Denied,
            Some(&long_target),
        );
        let target = capped.audit_log()[0].target.as_ref().unwrap();
        assert!(target.len() <= MAX_AUDIT_STRING_BYTES);
        assert!(target.ends_with('…'));

        capped.generation = u64::MAX;
        assert_eq!(capped.begin_generation(), u64::MAX);
        assert_eq!(capped.generation(), u64::MAX);
    }

    #[test]
    fn audit_retention_evicts_oldest_entries_in_batches_and_counts_them() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        let total = MAX_AUDIT_ENTRIES + 10;
        for _ in 0..total {
            runtime.record_host_call_decision(
                PluginId::new("retention-test"),
                "sessions.list",
                AuditDecision::Granted,
                None,
            );
        }

        let audit = runtime.audit_log();
        assert!(audit.len() <= MAX_AUDIT_ENTRIES);
        assert!(audit[0].seq > 0);
        assert_eq!(audit.last().map(|entry| entry.seq), Some(total as u64));
        assert_eq!(runtime.audit_evicted(), (MAX_AUDIT_ENTRIES / 4) as u64);
    }

    #[test]
    fn audit_age_retention_expires_the_leading_run_only() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        let plugin = PluginId::new("age-retention-test");
        for timestamp_ms in [0, 1_000, 2_000] {
            runtime.push_audit_at(
                plugin.clone(),
                Capability::new("host", "sessions.list"),
                "host.call",
                AuditDecision::Granted,
                None,
                timestamp_ms,
            );
        }
        runtime.push_audit_at(
            plugin.clone(),
            Capability::new("host", "sessions.list"),
            "host.call",
            AuditDecision::Granted,
            None,
            MAX_AUDIT_AGE_MS + 1_500,
        );

        let visible = runtime.audit_log_at(MAX_AUDIT_AGE_MS + 1_500);
        assert_eq!(
            visible.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            [3, 4]
        );
        assert_eq!(runtime.audit_expired_at(MAX_AUDIT_AGE_MS + 1_500), 2);
        assert_eq!(runtime.audit_evicted(), 0);
        assert_eq!(runtime.audit_log_at(MAX_AUDIT_AGE_MS + 2_000)[0].seq, 3);
        assert_eq!(runtime.audit_log_at(MAX_AUDIT_AGE_MS + 2_001)[0].seq, 4);
    }

    #[test]
    fn audit_age_retention_stops_at_a_backwards_clock_step() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        let plugin = PluginId::new("backwards-clock-test");
        for timestamp_ms in [10_000, 20_000, 5_000] {
            runtime.push_audit_at(
                plugin.clone(),
                Capability::new("host", "sessions.list"),
                "host.call",
                AuditDecision::Granted,
                None,
                timestamp_ms,
            );
        }
        runtime.push_audit_at(
            plugin,
            Capability::new("host", "sessions.list"),
            "host.call",
            AuditDecision::Granted,
            None,
            MAX_AUDIT_AGE_MS + 12_000,
        );

        let visible = runtime.audit_log_at(MAX_AUDIT_AGE_MS + 12_000);
        assert_eq!(
            visible.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            [2, 3, 4]
        );
        assert_eq!(runtime.audit_expired_at(MAX_AUDIT_AGE_MS + 12_000), 1);
    }

    #[test]
    fn audit_count_eviction_still_applies_when_nothing_is_old() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        let plugin = PluginId::new("count-retention-test");
        for _ in 0..=MAX_AUDIT_ENTRIES {
            runtime.push_audit_at(
                plugin.clone(),
                Capability::new("host", "sessions.list"),
                "host.call",
                AuditDecision::Granted,
                None,
                10_000,
            );
        }

        assert_eq!(
            runtime.audit_log_at(10_000).len(),
            MAX_AUDIT_ENTRIES + 1 - MAX_AUDIT_ENTRIES / 4
        );
        assert_eq!(runtime.audit_evicted(), (MAX_AUDIT_ENTRIES / 4) as u64);
        assert_eq!(runtime.audit_expired_at(10_000), 0);
    }

    #[test]
    fn audit_read_hides_and_counts_expired_entries_without_a_write() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        let plugin = PluginId::new("read-expiry-test");
        for timestamp_ms in [0, 1_000] {
            runtime.push_audit_at(
                plugin.clone(),
                Capability::new("host", "sessions.list"),
                "host.call",
                AuditDecision::Granted,
                None,
                timestamp_ms,
            );
        }

        assert_eq!(runtime.audit_log_at(MAX_AUDIT_AGE_MS + 500)[0].seq, 2);
        assert_eq!(runtime.audit_expired_at(MAX_AUDIT_AGE_MS + 500), 1);
        assert!(runtime.audit_log_at(MAX_AUDIT_AGE_MS + 1_001).is_empty());
        assert_eq!(runtime.audit_expired_at(MAX_AUDIT_AGE_MS + 1_001), 2);
        assert_eq!(runtime.audit_log_at(500).len(), 2);

        runtime.push_audit_at(
            plugin,
            Capability::new("host", "sessions.list"),
            "host.call",
            AuditDecision::Granted,
            None,
            MAX_AUDIT_AGE_MS + 1_001,
        );
        assert_eq!(runtime.audit_expired_at(MAX_AUDIT_AGE_MS + 1_001), 2);
        assert_eq!(runtime.audit_log_at(MAX_AUDIT_AGE_MS + 1_001).len(), 1);
        assert_eq!(runtime.audit_log_at(MAX_AUDIT_AGE_MS + 1_001)[0].seq, 3);
    }

    #[test]
    fn audit_entry_strings_are_bounded() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        runtime.push_audit_at(
            PluginId::new("bounded-strings-test"),
            Capability::new("h".repeat(MAX_AUDIT_STRING_BYTES * 2), "x"),
            &"o".repeat(MAX_AUDIT_STRING_BYTES * 2),
            AuditDecision::Granted,
            Some(&"t".repeat(MAX_AUDIT_STRING_BYTES * 2)),
            10_000,
        );

        let entry = &runtime.audit_log_at(10_000)[0];
        let total_string_bytes = entry.capability.as_str().len()
            + entry.operation.len()
            + entry.target.as_ref().map_or(0, String::len);
        assert!(
            total_string_bytes <= 3 * MAX_AUDIT_STRING_BYTES,
            "measured audit string bytes: {total_string_bytes}"
        );
    }

    #[test]
    fn audit_strings_are_capped_with_a_char_boundary_marker() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        let long_capability_id = "c".repeat(10_240);
        runtime.record_host_call_decision(
            PluginId::new("bounded-test"),
            &long_capability_id,
            AuditDecision::Denied,
            None,
        );
        let request = IoRequest {
            scheme: "x".repeat(10_000),
            target: "y".repeat(10_000),
            payload: serde_json::Value::Null,
        };
        // Reserved I/O is refused without an authorization audit record.
        assert!(runtime.io(PluginId::new("bounded-test"), request).is_err());
        assert_eq!(runtime.audit_log().len(), 1);
        runtime.record_host_call_decision(
            PluginId::new("bounded-test"),
            &long_capability_id,
            AuditDecision::Denied,
            Some(&"y".repeat(10_000)),
        );

        for entry in runtime.audit_log() {
            assert!(entry.capability.as_str().len() <= MAX_AUDIT_STRING_BYTES);
            assert!(entry.operation.len() <= MAX_AUDIT_STRING_BYTES);
        }
        assert!(runtime.audit_log()[0].capability.as_str().ends_with('…'));
        assert!(runtime.audit_log()[1].capability.as_str().ends_with('…'));

        let straddling = format!("{}é-rest", "a".repeat(MAX_AUDIT_STRING_BYTES - 4));
        let bounded = bound_audit_string(&straddling);
        assert!(bounded.len() <= MAX_AUDIT_STRING_BYTES);
        assert!(bounded.ends_with('…'));
        assert!(!bounded.ends_with("é…"));
    }

    #[test]
    fn audit_session_is_recorded_for_granted_and_denied_host_calls() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        runtime.record_host_call_decision_in_session(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Granted,
            None,
            Some(7),
        );
        runtime.record_host_call_decision_in_session(
            PluginId::new("p"),
            "sessions.kill",
            AuditDecision::Denied,
            None,
            Some(9),
        );

        assert_eq!(runtime.audit_log()[0].session, Some(7));
        assert_eq!(runtime.audit_log()[1].session, Some(9));
    }

    #[test]
    fn audit_session_defaults_to_none_for_the_legacy_and_capability_paths() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        runtime
            .manifest
            .granted
            .insert(Capability::new("notify", "src"));
        runtime.record_host_call_decision(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Granted,
            None,
        );
        // The capability-checked path (notify) records no session either.
        runtime
            .notify(PluginId::new("p"), Alert::new("src", "message"))
            .unwrap();
        runtime.record_host_call_decision_in_session(
            PluginId::new("p"),
            "sessions.kill",
            AuditDecision::Denied,
            None,
            None,
        );

        assert_eq!(runtime.audit_log()[0].session, None);
        assert_eq!(runtime.audit_log()[1].session, None);
        assert_eq!(runtime.audit_log()[2].session, None);
    }

    #[test]
    fn audit_session_stays_with_its_own_entry_and_outcome_still_attaches() {
        let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
        runtime.record_host_call_decision_in_session(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Granted,
            None,
            Some(1),
        );
        let (generation, first_seq) = (runtime.generation(), runtime.last_audit_seq());
        runtime.record_host_call_decision_in_session(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Granted,
            None,
            Some(2),
        );

        assert!(runtime.record_host_call_outcome(generation, first_seq, AuditOutcome::Succeeded));
        assert_eq!(runtime.audit_log()[0].session, Some(1));
        assert!(runtime.audit_log()[0].outcome.is_some());
        assert_eq!(runtime.audit_log()[1].session, Some(2));
    }

    #[test]
    fn state_access_audits_invalid_plugin_ids_without_panicking() {
        for id in ["", "bad\u{7}"] {
            let plugin = PluginId::new(id);
            let mut runtime = PluginRuntime::new(NegotiatedManifest::default());
            assert!(matches!(
                runtime.state_set(plugin.clone(), "key", serde_json::Value::Null),
                Err(PluginApiError::CapabilityDenied { .. })
            ));
            assert!(matches!(
                runtime.state_get(plugin, "key"),
                Err(PluginApiError::CapabilityDenied { .. })
            ));
        }
    }

    #[test]
    fn io_capability_parsing_strips_credentials_ports_and_paths() {
        for (url, host) in [
            ("https://api.example.com/v1", "api.example.com"),
            ("https://user@api.example.com:8443/v1", "api.example.com"),
            ("api.example.com?query=1", "api.example.com"),
            ("api.example.com#fragment", "api.example.com"),
        ] {
            assert_eq!(host_from_url(url), host);
            assert_eq!(
                IoRequest::network("GET", url).required_capability(),
                Capability::new("network", host)
            );
        }
    }

    #[test]
    fn surface_cache_tracks_changes_invalidation_and_degradation() {
        let mut cache = SurfaceCache::default();
        let missing = SurfaceId::new("missing");
        assert!(cache.is_dirty(&missing));
        assert!(cache.view(&missing).is_none());
        let degraded = cache.degrade(&missing, DegradeReason::Crash);
        assert!(degraded.degraded);
        assert_eq!(degraded.text_content(), "⚠");

        let surface = SurfaceId::new("status");
        let original = View::line([Span::styled("working", StyleRole::Default)]);
        assert!(cache.update(surface.clone(), original.clone()).changed);
        assert!(!cache.update(surface.clone(), original.clone()).changed);
        assert_eq!(cache.view(&surface), Some(&original));
        assert!(!cache.is_dirty(&surface));
        cache.invalidate(&surface);
        assert!(cache.is_dirty(&surface));

        let degraded = cache.degrade(&surface, DegradeReason::RenderBudgetExceeded);
        assert!(degraded.degraded);
        assert_eq!(degraded.text_content(), "working ⚠");
        assert_eq!(cache.view(&surface), Some(&original));
    }

    #[test]
    fn degrading_a_multi_row_view_marks_its_effective_rows() {
        // `rows` is the effective content of a multi-row view; a marker added
        // only to `spans` would be invisible to the renderer.
        let mut cache = SurfaceCache::default();
        let surface = SurfaceId::new("panel");
        let original = View::multi([
            vec![Span::styled("one", StyleRole::Default)],
            vec![Span::styled("two", StyleRole::Default)],
        ]);
        cache.update(surface.clone(), original.clone());
        let degraded = cache.degrade(&surface, DegradeReason::Crash);
        assert!(degraded.degraded);
        assert_eq!(degraded.text_content(), "one\ntwo ⚠");
        let rows = degraded.view.effective_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            degraded
                .view
                .spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            "one ⚠"
        );
        assert_eq!(
            degraded.view.spans.last().map(|span| span.role),
            Some(StyleRole::Warning)
        );
        assert_eq!(
            rows[1]
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>(),
            "two ⚠"
        );
        assert_eq!(
            rows[1].last().map(|span| span.role),
            Some(StyleRole::Warning)
        );
        assert_eq!(cache.view(&surface), Some(&original));
    }

    fn current_host_contract() -> HostContract {
        HostContract::new(API_VERSION)
            .with_extension_support(HOST_EXTENSION_SUPPORT.iter().cloned())
            .with_grants(
                HOST_EXTENSION_SUPPORT
                    .iter()
                    .filter_map(|row| row.required_capability)
                    .filter_map(Capability::parse),
            )
    }

    fn support_spec(
        point: ExtensionPoint,
        capabilities: Vec<Capability>,
        mode: PluginMode,
    ) -> PluginSpec {
        PluginSpec {
            manifest: PluginManifest {
                id: PluginId::new("support-test"),
                name: "Support test".into(),
                version: "1.0.0".into(),
                api: API_VERSION,
                capabilities,
                contributions: vec![Contribution {
                    id: ContributionId::new("support-test.row"),
                    extension_point: point,
                    label: "Support test".into(),
                    surface: Some(SurfaceId::new("support-test.surface")),
                    cadence: CadenceHint::OnDemand,
                    metadata: Default::default(),
                    caps: serde_json::Value::Null,
                    chord: None,
                }],
            },
            command: vec!["true".into()],
            cwd: String::new(),
            env: Default::default(),
            timeout_secs: 5,
            scopes: Vec::new(),
            mode,
            enabled: true,
            background: false,
            trusted_native: false,
        }
    }

    #[test]
    fn cadence_rejected_contribution_does_not_claim_the_issue_provider_slot() {
        // The first IssueProvider asks for an unsupported cadence; the second is
        // valid. Rejecting the first must not leave the second refused as a
        // duplicate of a provider that was never accepted.
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::IssueProvider,
            vec![Capability::new("surface", "provider")],
            PluginMode::Resident,
        );
        spec.manifest.contributions[0].cadence = CadenceHint::Interval { millis: 1000 };
        let mut valid = spec.manifest.contributions[0].clone();
        valid.id = ContributionId::new("support-test.valid");
        valid.surface = Some(SurfaceId::new("support-test.valid-surface"));
        valid.cadence = CadenceHint::OnDemand;
        spec.manifest.contributions.push(valid);

        let negotiated = host.negotiate_spec(&spec).unwrap();
        let accepted: Vec<_> = negotiated
            .accepted_contributions
            .iter()
            .map(|contribution| contribution.id.as_str())
            .collect();
        assert_eq!(accepted, ["support-test.valid"]);
        assert_eq!(negotiated.rejected_contributions.len(), 1);
        assert!(
            negotiated.rejected_contributions[0]
                .reason
                .contains("does not support cadence interval"),
            "{:?}",
            negotiated.rejected_contributions
        );
    }

    #[test]
    fn app_tabs_require_resident_mode_background_permission_and_surface() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::AppTab,
            vec![
                Capability::new("surface", "app"),
                Capability::new("background", "sync"),
            ],
            PluginMode::OneShot,
        );
        spec.manifest.api = API_VERSION;
        assert!(
            host.negotiate_spec(&spec)
                .unwrap()
                .accepted_contributions
                .is_empty()
        );

        spec.mode = PluginMode::Resident;
        let denied = host.negotiate_spec(&spec).unwrap();
        let background = Capability::new("background", "sync");
        assert_eq!(denied.accepted_contributions.len(), 1);
        assert!(denied.denied.contains(&background));
        assert!(!denied.granted.contains(&background));

        spec.background = true;
        let permitted = host.negotiate_spec(&spec).unwrap();
        assert!(permitted.granted.contains(&background));
        assert!(!permitted.denied.contains(&background));

        spec.manifest.api = ApiVersion::new(0, 3, 0);
        let older = host.negotiate_spec(&spec).unwrap();
        assert!(
            older.rejected_contributions[0]
                .reason
                .contains("requires API 0.4.0")
        );

        spec.manifest.api = API_VERSION;
        spec.manifest.contributions[0].surface = None;
        let no_surface = host.negotiate_spec(&spec).unwrap();
        assert!(
            no_surface.rejected_contributions[0]
                .reason
                .contains("AppTab requires a surface")
        );
        assert_eq!(
            no_surface.rejected_contributions[0].kind,
            RejectionKind::MissingSurface
        );
    }

    #[test]
    fn v0_3_manifest_still_negotiates_statusbar_contribution() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::StatusBarSegment,
            vec![Capability::new("surface", "statusbar")],
            PluginMode::Resident,
        );
        spec.manifest.api = ApiVersion::new(0, 3, 0);
        let negotiated = host.negotiate_spec(&spec).unwrap();
        assert_eq!(
            negotiated.accepted_contributions,
            spec.manifest.contributions
        );
    }

    #[test]
    fn v0_4_manifest_still_negotiates_on_a_v0_5_host() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::StatusBarSegment,
            vec![Capability::new("surface", "statusbar")],
            PluginMode::Resident,
        );
        spec.manifest.api = ApiVersion::new(0, 4, 0);
        let negotiated = host.negotiate_spec(&spec).unwrap();
        assert_eq!(
            negotiated.accepted_contributions,
            spec.manifest.contributions
        );
    }

    #[test]
    fn row_field_negotiation_is_capability_and_mode_gated() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::WorktreeField,
            vec![Capability::new("surface", "rowfield")],
            PluginMode::Resident,
        );
        spec.manifest.contributions[0].caps = serde_json::json!({
            "field": "ci",
            "slot": "badge"
        });
        assert_eq!(
            host.negotiate_spec(&spec)
                .unwrap()
                .accepted_contributions
                .len(),
            1
        );

        let mut old = spec.clone();
        old.manifest.api = ApiVersion::new(0, 4, 0);
        let old_negotiated = host.negotiate_spec(&old).unwrap();
        assert!(old_negotiated.accepted_contributions.is_empty());
        assert!(
            old_negotiated.rejected_contributions[0]
                .reason
                .contains("requires API 0.5.0")
        );

        let mut missing_capability = spec.clone();
        missing_capability.manifest.capabilities.clear();
        let rejected = host.negotiate_spec(&missing_capability).unwrap();
        assert!(
            rejected.rejected_contributions[0]
                .reason
                .contains("requires declared capability surface:rowfield")
        );

        let mut one_shot = spec;
        one_shot.mode = PluginMode::OneShot;
        let rejected = host.negotiate_spec(&one_shot).unwrap();
        assert!(
            rejected.rejected_contributions[0]
                .reason
                .contains("does not support mode one_shot")
        );
    }

    #[test]
    fn row_update_wire_round_trips_with_empty_rows() {
        let message = RpcMessage::notification(
            PluginCallback::Render,
            serde_json::json!({
                "surface": "ci",
                "rows": [{"worktree": "/tmp/a", "text": "ok", "role": "Good"}]
            }),
        );
        let encoded = serde_json::to_string(&message).unwrap();
        let decoded: RpcMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.params["rows"][0]["role"], "Good");
        let empty = serde_json::to_value(RowUpdate {
            worktree: "/tmp/a".into(),
            text: String::new(),
            role: RowRole::Dim,
            ttl_secs: None,
            until_scan: false,
        })
        .unwrap();
        assert_eq!(empty["text"], "");
    }

    #[test]
    fn row_update_transient_fields_round_trip_and_default() {
        // Defaults are omitted on the wire, so a 0.6 host emits 0.5-shaped JSON.
        let plain = RowUpdate {
            worktree: "/tmp/a".into(),
            text: "ok".into(),
            role: RowRole::Good,
            ttl_secs: None,
            until_scan: false,
        };
        let encoded = serde_json::to_value(&plain).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({"worktree": "/tmp/a", "text": "ok", "role": "Good"})
        );
        assert_eq!(serde_json::from_value::<RowUpdate>(encoded).unwrap(), plain);

        // Old-shape (0.5) JSON still deserializes, with both fields defaulted.
        let old: RowUpdate = serde_json::from_value(
            serde_json::json!({"worktree": "main", "text": "w", "role": "Warn"}),
        )
        .unwrap();
        assert_eq!(old.ttl_secs, None);
        assert!(!old.until_scan);

        let transient = RowUpdate {
            worktree: "/tmp/a".into(),
            text: "rebasing".into(),
            role: RowRole::Accent,
            ttl_secs: Some(30),
            until_scan: true,
        };
        let encoded = serde_json::to_value(&transient).unwrap();
        assert_eq!(encoded["ttl_secs"], 30);
        assert_eq!(encoded["until_scan"], true);
        assert_eq!(
            serde_json::from_value::<RowUpdate>(encoded).unwrap(),
            transient
        );
        assert_eq!(WORKTREE_SCANNED_EVENT, "thegn.worktree_scanned");
        assert_eq!(MAX_ROW_TTL_SECS, 86_400);
    }

    #[test]
    fn state_keys_of_colon_bearing_plugin_ids_do_not_alias() {
        // Plugin ids may contain `:`; a joined `"<plugin>:<key>"` slot let
        // plugin `a:b` read and overwrite plugin `a`'s key `b:c`.
        let mut runtime = PluginRuntime::new(NegotiatedManifest {
            granted: [
                Capability::new("state", "a"),
                Capability::new("state", "a:b"),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        runtime
            .state_set(PluginId::new("a"), "b:c", serde_json::json!("secret"))
            .unwrap();
        assert_eq!(runtime.state_get(PluginId::new("a:b"), "c").unwrap(), None);
        runtime
            .state_set(PluginId::new("a:b"), "c", serde_json::json!("clobber"))
            .unwrap();
        assert_eq!(
            runtime.state_get(PluginId::new("a"), "b:c").unwrap(),
            Some(serde_json::json!("secret"))
        );
    }

    #[test]
    fn io_capability_host_stops_at_a_backslash_like_whatwg_parsers() {
        for (url, host) in [
            ("http://evil.example\\@good.example/", "evil.example"),
            ("https://evil.example\\good.example", "evil.example"),
            ("http://u:p@evil.example:80\\x@good.example", "evil.example"),
        ] {
            assert_eq!(host_from_url(url), host, "{url}");
            assert_eq!(
                IoRequest::network("GET", url).required_capability(),
                Capability::new("network", host)
            );
        }
    }

    #[test]
    fn io_capability_parsing_handles_ipv6_literals_and_host_case() {
        for (url, host) in [
            ("http://[::1]:8080/", "[::1]"),
            ("http://[::1]/", "[::1]"),
            ("https://user@[2001:DB8::1]:443/x", "[2001:db8::1]"),
            ("http://API.Example.com/", "api.example.com"),
            ("https://User@API.Example.COM:8443/v1", "api.example.com"),
        ] {
            assert_eq!(host_from_url(url), host);
            assert_eq!(
                IoRequest::network("GET", url).required_capability(),
                Capability::new("network", host)
            );
        }
    }

    #[test]
    fn statusbar_update_and_invalidate_refuse_app_and_rowfield_surfaces() {
        for (point, kind) in [
            (ExtensionPoint::AppTab, "app"),
            (ExtensionPoint::WorktreeField, "rowfield"),
        ] {
            let plugin = PluginId::new("view-kind-test");
            let is_row_field = point == ExtensionPoint::WorktreeField;
            let mut spec = support_spec(
                point,
                vec![
                    Capability::new("surface", kind),
                    Capability::new("surface", "unknown"),
                ],
                PluginMode::Resident,
            );
            if is_row_field {
                spec.manifest.contributions[0].caps = serde_json::json!({"field": "ci"});
            }
            let negotiated = current_host_contract()
                .with_grants([Capability::new("surface", "unknown")])
                .negotiate_spec(&spec)
                .unwrap();
            assert!(
                negotiated
                    .granted
                    .contains(&Capability::new("surface", "unknown"))
            );
            let surface = spec.manifest.contributions[0].surface.clone().unwrap();
            let mut runtime = PluginRuntime::new(negotiated);

            assert!(matches!(
                runtime.update(
                    plugin.clone(),
                    surface.clone(),
                    View::line([Span::styled("x", StyleRole::Accent)])
                ),
                Err(PluginApiError::CapabilityDenied { .. })
            ));
            let audit = runtime.audit_log().last().unwrap();
            assert_eq!(audit.operation, "update");
            assert_eq!(audit.decision, AuditDecision::Denied);
            assert_eq!(audit.capability, Capability::new("surface", "unknown"));
            assert!(runtime.view(&surface).is_none());
            assert_eq!(runtime.view_bytes, 0);

            assert!(matches!(
                runtime.invalidate(plugin.clone(), surface.clone()),
                Err(PluginApiError::CapabilityDenied { .. })
            ));
            let audit = runtime.audit_log().last().unwrap();
            assert_eq!(audit.operation, "invalidate");
            assert_eq!(audit.decision, AuditDecision::Denied);
            assert_eq!(audit.capability, Capability::new("surface", "unknown"));
            assert!(runtime.view(&surface).is_none());
            assert_eq!(runtime.view_bytes, 0);
        }
    }

    #[test]
    fn authorize_app_update_audits_app_capability_and_checks_surface_quota() {
        let plugin = PluginId::new("app-update-test");
        let spec = support_spec(
            ExtensionPoint::AppTab,
            vec![Capability::new("surface", "app")],
            PluginMode::Resident,
        );
        let negotiated = current_host_contract().negotiate_spec(&spec).unwrap();
        let contribution = spec.manifest.contributions[0].clone();
        let mut runtime = PluginRuntime::new(negotiated);
        runtime
            .register(plugin.clone(), contribution.clone())
            .unwrap();

        assert!(
            runtime
                .authorize_app_update(plugin.clone(), contribution.surface.as_ref().unwrap())
                .is_ok()
        );
        let audit = runtime.audit_log().last().unwrap();
        assert_eq!(audit.capability, Capability::new("surface", "app"));
        assert_eq!(audit.operation, "app.update");

        let oversized = SurfaceId::new("s".repeat(MAX_PLUGIN_IDENTIFIER_BYTES + 1));
        assert!(matches!(
            runtime.authorize_app_update(plugin, &oversized),
            Err(PluginApiError::QuotaExceeded {
                what: "surface identifier bytes",
                ..
            })
        ));
    }

    #[test]
    fn authorize_row_field_update_audits_rowfield_capability_and_checks_surface_quota() {
        let plugin = PluginId::new("row-update-test");
        let mut spec = support_spec(
            ExtensionPoint::WorktreeField,
            vec![Capability::new("surface", "rowfield")],
            PluginMode::Resident,
        );
        spec.manifest.contributions[0].caps = serde_json::json!({"field": "ci"});
        let negotiated = current_host_contract().negotiate_spec(&spec).unwrap();
        let surface = spec.manifest.contributions[0].surface.clone().unwrap();
        let mut runtime = PluginRuntime::new(negotiated);
        assert!(
            runtime
                .authorize_row_field_update(plugin.clone(), &surface)
                .is_ok()
        );
        let audit = runtime.audit_log().last().unwrap();
        assert_eq!(audit.capability, Capability::new("surface", "rowfield"));
        assert_eq!(audit.operation, "rowfield.update");
        assert!(
            runtime
                .authorize_row_field_update(plugin.clone(), &SurfaceId::new("undeclared"))
                .is_err()
        );
        let oversized = SurfaceId::new("s".repeat(MAX_PLUGIN_IDENTIFIER_BYTES + 1));
        assert!(matches!(
            runtime.authorize_row_field_update(plugin, &oversized),
            Err(PluginApiError::QuotaExceeded {
                what: "surface identifier bytes",
                ..
            })
        ));
    }

    #[test]
    fn current_host_support_tables_are_complete_and_unique() {
        let expected_points = [
            "WorktreeField",
            "AppTab",
            "StatusBarSegment",
            "PanelSection",
            "SidebarTab",
            "PaletteAction",
            "NotificationSource",
            "HarnessAdapter",
            "ProgramAdapter",
            "Theme",
            "Automation",
            "DataSource",
            "IssueProvider",
            "CiProvider",
            "ForgeProvider",
            "DebugAdapter",
        ];
        let actual = HOST_EXTENSION_SUPPORT
            .iter()
            .map(|row| row.extension_point.wire_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(actual.len(), HOST_EXTENSION_SUPPORT.len());
        assert_eq!(actual, expected_points.into_iter().collect());

        let verbs = HOST_VERB_SUPPORT
            .iter()
            .map(|row| row.verb)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(verbs.len(), HOST_VERB_SUPPORT.len());
        assert_eq!(verbs, HostVerb::ALL.iter().copied().collect());
    }

    #[test]
    fn io_verb_is_reserved_in_the_support_matrix() {
        let row = HOST_VERB_SUPPORT
            .iter()
            .find(|row| row.verb == HostVerb::Io)
            .expect("io has a host support row");

        assert_eq!(row.state, SupportState::Reserved);
        assert_eq!(row.authority, "none");
        assert!(row.modes.is_empty());
        assert!(row.owner.contains("THE-162"));
    }

    #[test]
    fn host_value_verb_is_reserved_in_the_support_matrix() {
        // No production path seeds `PluginRuntime::with_host_value`, so a
        // wired `host.value` would answer `null` for every key.
        let row = HOST_VERB_SUPPORT
            .iter()
            .find(|row| row.verb == HostVerb::HostValue)
            .expect("host.value has a host support row");

        assert_eq!(row.state, SupportState::Reserved);
        assert_eq!(row.authority, "none");
        assert!(row.modes.is_empty());
        assert!(row.owner.contains("THE-162"));
    }

    #[test]
    fn subscribe_authority_requires_an_accepted_worktree_field() {
        let row = HOST_VERB_SUPPORT
            .iter()
            .find(|row| row.verb == HostVerb::Subscribe)
            .expect("subscribe has a host support row");

        assert_eq!(row.state, SupportState::Wired);
        assert_eq!(
            row.authority,
            "accepted WorktreeField contribution with valid caps"
        );
        assert_eq!(row.modes, RESIDENT_MODE);
    }

    #[test]
    fn debug_adapter_extension_point_negotiates_reserved() {
        let point = ExtensionPoint::DebugAdapter;
        let encoded = serde_json::to_value(&point).unwrap();
        assert_eq!(encoded, serde_json::json!("DebugAdapter"));
        let decoded: ExtensionPoint = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, point);

        let spec = support_spec(
            point,
            vec![Capability::new("surface", "debug")],
            PluginMode::Resident,
        );
        let negotiation = current_host_contract().negotiate_spec(&spec).unwrap();
        assert_eq!(
            negotiation.rejected_contributions[0].reason,
            "unsupported extension point DebugAdapter: reserved by THE-102"
        );
    }

    #[test]
    fn deferred_adapter_points_negotiate_as_typed_unsupported_contributions() {
        let host = current_host_contract();
        let cases = [
            (ExtensionPoint::Automation, "automation"),
            (ExtensionPoint::HarnessAdapter, "harness"),
            (ExtensionPoint::ProgramAdapter, "program"),
            (ExtensionPoint::CiProvider, "provider"),
            (ExtensionPoint::ForgeProvider, "provider"),
        ];

        for (point, capability) in cases {
            let spec = support_spec(
                point.clone(),
                vec![Capability::new("surface", capability)],
                PluginMode::Resident,
            );
            let negotiation = host.negotiate_spec(&spec).unwrap();
            assert!(negotiation.accepted_contributions.is_empty());
            assert_eq!(negotiation.unsupported_contributions.len(), 1);
            assert_eq!(
                negotiation.unsupported_contributions[0].extension_point,
                point
            );
            assert_eq!(
                negotiation.rejected_contributions[0].reason,
                host.support_for(&point).unwrap().unavailable_reason()
            );
            assert_eq!(
                negotiation.rejected_contributions[0].kind,
                RejectionKind::Unsupported {
                    state: Some(SupportState::Reserved)
                },
                "{} must be a typed unsupported rejection",
                point.wire_name()
            );
        }
    }

    #[test]
    fn adapter_dispositions_record_one_decision_per_non_ui_adapter() {
        let points = ADAPTER_DISPOSITIONS
            .iter()
            .map(|row| row.extension_point.wire_name())
            .collect::<Vec<_>>();
        assert_eq!(
            points,
            [
                "Automation",
                "HarnessAdapter",
                "ProgramAdapter",
                "CiProvider",
                "ForgeProvider"
            ]
        );
        for row in ADAPTER_DISPOSITIONS {
            let name = row.extension_point.wire_name();
            let support = HOST_EXTENSION_SUPPORT
                .iter()
                .find(|support| support.extension_point == row.extension_point)
                .unwrap_or_else(|| panic!("{name} has no support row"));
            assert_eq!(
                support.required_capability,
                Some(row.capability),
                "{name}: disposition capability differs from its support row"
            );
            assert_eq!(
                support.state == SupportState::Wired,
                row.decision == AdapterDecision::Adopt,
                "{name}: only adopted adapters may be wired"
            );
            assert!(row.owner_issue.starts_with("THE-"), "{name}: owner issue");
            for text in [row.reason, row.lifecycle_and_resources, row.trust_boundary] {
                assert!(!text.trim().is_empty(), "{name}: empty disposition field");
                assert!(!text.contains('|'), "{name}: field breaks the table");
            }
            if row.decision != AdapterDecision::Adopt {
                assert!(
                    row.host_call_scopes.is_empty(),
                    "{name}: a non-adopted adapter must not claim host-call scopes"
                );
                assert!(support.modes.is_empty() && support.callbacks.is_empty());
            }
        }
    }

    #[test]
    fn every_non_wired_point_negotiates_as_typed_unsupported() {
        let host = current_host_contract();
        for row in HOST_EXTENSION_SUPPORT
            .iter()
            .filter(|row| row.state != SupportState::Wired)
        {
            let capability = Capability::parse(row.required_capability.unwrap()).unwrap();
            for mode in [PluginMode::OneShot, PluginMode::Resident] {
                let spec =
                    support_spec(row.extension_point.clone(), vec![capability.clone()], mode);
                let negotiation = host.negotiate_spec(&spec).unwrap();
                assert_eq!(
                    negotiation.rejected_contributions[0].kind,
                    RejectionKind::Unsupported {
                        state: Some(row.state)
                    },
                    "{} in {}",
                    row.extension_point.wire_name(),
                    mode.wire_name()
                );
                assert!(
                    !negotiation
                        .supported_extension_points
                        .contains(&row.extension_point)
                );
            }
        }
        let unknown = support_spec(
            ExtensionPoint::Unknown("FutureThing".into()),
            Vec::new(),
            PluginMode::Resident,
        );
        let negotiation = host.negotiate_spec(&unknown).unwrap();
        assert_eq!(
            negotiation.rejected_contributions[0].kind,
            RejectionKind::Unsupported { state: None }
        );
    }

    #[test]
    fn generated_support_markdown_lists_every_point_with_its_api_version() {
        let matrix = extension_support_markdown();
        let lines = matrix.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), HOST_EXTENSION_SUPPORT.len() + 2);
        let width = lines[0].chars().count();
        assert!(lines.iter().all(|line| line.chars().count() == width));
        for (line, row) in lines[2..].iter().zip(HOST_EXTENSION_SUPPORT) {
            let cells = line
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect::<Vec<_>>();
            assert_eq!(cells[0], format!("`{}`", row.extension_point.wire_name()));
            assert_eq!(cells[1], row.state.as_str().replace('_', " "));
            assert_eq!(cells[6], row.since.to_string());
        }
        let dispositions = adapter_disposition_markdown();
        assert_eq!(dispositions.lines().count(), ADAPTER_DISPOSITIONS.len() + 2);
        assert!(dispositions.contains("| `CiProvider` "));
    }

    #[test]
    fn support_negotiation_reports_missing_reserved_and_mode_reasons() {
        let host = current_host_contract();
        let missing = support_spec(
            ExtensionPoint::StatusBarSegment,
            Vec::new(),
            PluginMode::OneShot,
        );
        let neg = host.negotiate_spec(&missing).unwrap();
        assert!(neg.accepted_contributions.is_empty());
        assert_eq!(
            neg.rejected_contributions[0].reason,
            "extension point StatusBarSegment requires declared capability surface:statusbar"
        );
        assert_eq!(
            neg.rejected_contributions[0].kind,
            RejectionKind::MissingCapability
        );

        let reserved = support_spec(
            ExtensionPoint::PanelSection,
            vec![Capability::new("surface", "panel")],
            PluginMode::Resident,
        );
        let neg = host.negotiate_spec(&reserved).unwrap();
        assert_eq!(
            neg.rejected_contributions[0].reason,
            "unsupported extension point PanelSection: reserved by THE-108"
        );
        assert_eq!(
            neg.rejected_contributions[0].kind,
            RejectionKind::Unsupported {
                state: Some(SupportState::Reserved)
            }
        );

        let one_shot_provider = support_spec(
            ExtensionPoint::IssueProvider,
            vec![Capability::new("surface", "provider")],
            PluginMode::OneShot,
        );
        let neg = host.negotiate_spec(&one_shot_provider).unwrap();
        assert!(
            !neg.rejected_contributions[0]
                .reason
                .contains("requires declared capability")
        );
        assert!(
            neg.rejected_contributions[0]
                .reason
                .contains("does not support mode one_shot")
        );
        assert_eq!(
            neg.rejected_contributions[0].kind,
            RejectionKind::ModeOrCadence
        );
    }

    #[test]
    fn negotiation_rejects_extensions_newer_than_the_manifest_api() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::IssueProvider,
            vec![Capability::new("surface", "provider")],
            PluginMode::Resident,
        );
        spec.manifest.api = ApiVersion::new(0, 1, 0);
        let negotiated = host.negotiate_spec(&spec).unwrap();
        assert!(negotiated.accepted_contributions.is_empty());
        assert_eq!(negotiated.rejected_contributions.len(), 1);
        assert!(
            negotiated.rejected_contributions[0]
                .reason
                .contains("requires API 0.2.0")
        );
        assert_eq!(
            negotiated.rejected_contributions[0].kind,
            RejectionKind::RequiresNewerApi
        );
    }

    #[test]
    fn negotiation_rejects_a_later_duplicate_contribution_id() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::StatusBarSegment,
            vec![Capability::new("surface", "statusbar")],
            PluginMode::Resident,
        );
        let mut duplicate = spec.manifest.contributions[0].clone();
        duplicate.label = "Second declaration".into();
        spec.manifest.contributions.push(duplicate);
        let negotiated = host.negotiate_spec(&spec).unwrap();
        assert_eq!(negotiated.accepted_contributions.len(), 1);
        assert_eq!(negotiated.rejected_contributions.len(), 1);
        assert!(
            negotiated.rejected_contributions[0]
                .reason
                .contains("duplicate contribution id support-test.row")
        );
        assert_eq!(
            negotiated.rejected_contributions[0].kind,
            RejectionKind::Duplicate
        );
    }

    #[test]
    fn negotiation_rejects_a_later_contribution_on_a_duplicate_surface() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::StatusBarSegment,
            vec![Capability::new("surface", "statusbar")],
            PluginMode::Resident,
        );
        let mut duplicate = spec.manifest.contributions[0].clone();
        duplicate.id = ContributionId::new("support-test.second");
        duplicate.label = "Second".into();
        spec.manifest.contributions.push(duplicate);

        let negotiated = host.negotiate_spec(&spec).unwrap();
        assert_eq!(negotiated.accepted_contributions.len(), 1);
        assert_eq!(negotiated.rejected_contributions.len(), 1);
        assert_eq!(
            negotiated.rejected_contributions[0]
                .contribution
                .id
                .as_str(),
            "support-test.second"
        );
        assert!(
            negotiated.rejected_contributions[0]
                .reason
                .contains("duplicate surface support-test.surface")
        );
        assert_eq!(
            negotiated.rejected_contributions[0].kind,
            RejectionKind::Duplicate
        );
    }

    #[test]
    fn negotiation_rejects_a_second_issue_provider_contribution() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::IssueProvider,
            vec![Capability::new("surface", "provider")],
            PluginMode::Resident,
        );
        let mut second = spec.manifest.contributions[0].clone();
        second.id = ContributionId::new("support-test.second");
        second.label = "Second".into();
        second.surface = Some(SurfaceId::new("support-test.second-surface"));
        spec.manifest.contributions.push(second);

        let negotiated = host.negotiate_spec(&spec).unwrap();
        assert_eq!(negotiated.accepted_contributions.len(), 1);
        assert_eq!(
            negotiated.accepted_contributions[0].id.as_str(),
            "support-test.row"
        );
        assert_eq!(negotiated.rejected_contributions.len(), 1);
        assert_eq!(
            negotiated.rejected_contributions[0]
                .contribution
                .id
                .as_str(),
            "support-test.second"
        );
        let reason = &negotiated.rejected_contributions[0].reason;
        assert!(reason.contains("one IssueProvider"));
        assert!(reason.contains("support-test.row"));
    }

    #[test]
    fn negotiation_keeps_one_issue_provider_beside_other_points() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::IssueProvider,
            vec![
                Capability::new("surface", "provider"),
                Capability::new("surface", "statusbar"),
            ],
            PluginMode::Resident,
        );
        let mut status = spec.manifest.contributions[0].clone();
        status.id = ContributionId::new("support-test.status");
        status.extension_point = ExtensionPoint::StatusBarSegment;
        status.label = "Status".into();
        status.surface = Some(SurfaceId::new("support-test.status-surface"));
        spec.manifest.contributions.push(status);

        let negotiated = host.negotiate_spec(&spec).unwrap();
        assert_eq!(negotiated.accepted_contributions.len(), 2);
        assert!(negotiated.rejected_contributions.is_empty());
    }

    #[test]
    fn negotiation_accepts_distinct_surfaces_and_surfaceless_contributions() {
        let host = current_host_contract();
        let mut spec = support_spec(
            ExtensionPoint::StatusBarSegment,
            vec![Capability::new("surface", "statusbar")],
            PluginMode::Resident,
        );
        let mut distinct = spec.manifest.contributions[0].clone();
        distinct.id = ContributionId::new("support-test.distinct");
        distinct.surface = Some(SurfaceId::new("support-test.other-surface"));
        let mut surfaceless = distinct.clone();
        surfaceless.id = ContributionId::new("support-test.surfaceless");
        surfaceless.surface = None;
        spec.manifest.contributions.extend([distinct, surfaceless]);

        let negotiated = host.negotiate_spec(&spec).unwrap();
        assert_eq!(negotiated.accepted_contributions.len(), 3);
        assert!(negotiated.rejected_contributions.is_empty());
    }

    #[test]
    fn capability_parser_rejects_empty_components_and_controls() {
        for invalid in [":x", "x:", "a\u{7}:b"] {
            assert!(Capability::parse(invalid).is_none(), "{invalid:?}");
        }
        assert_eq!(
            Capability::parse("network:api.example.com:443")
                .unwrap()
                .as_str(),
            "network:api.example.com:443"
        );
    }

    #[test]
    fn negotiation_validates_versions_grants_cadence_and_support_metadata() {
        let host = current_host_contract();
        assert_eq!(host.extension_support().len(), HOST_EXTENSION_SUPPORT.len());

        for incompatible in [
            ApiVersion::new(1, 0, 0),
            ApiVersion::new(API_VERSION.major, API_VERSION.minor + 1, 0),
        ] {
            let mut spec = support_spec(
                ExtensionPoint::StatusBarSegment,
                vec![Capability::new("surface", "statusbar")],
                PluginMode::OneShot,
            );
            spec.manifest.api = incompatible;
            let error = match host.negotiate(&spec.manifest) {
                Err(error) => error,
                Ok(_) => panic!("incompatible plugin API must be rejected"),
            };
            assert_eq!(
                error,
                PluginApiError::IncompatibleApi {
                    required: API_VERSION,
                    got: incompatible,
                }
            );
        }

        let granted = Capability::new("surface", "statusbar");
        let denied = Capability::new("network", "private.example.com");
        let spec = support_spec(
            ExtensionPoint::StatusBarSegment,
            vec![granted.clone(), denied.clone()],
            PluginMode::OneShot,
        );
        let negotiated = host.negotiate(&spec.manifest).unwrap();
        assert!(negotiated.is_capability_granted(&granted));
        assert!(negotiated.is_capability_denied(&denied));
        assert!(!negotiated.is_capability_denied(&granted));

        let mut wrong_cadence = support_spec(
            ExtensionPoint::StatusBarSegment,
            vec![Capability::new("surface", "statusbar")],
            PluginMode::Resident,
        );
        wrong_cadence.manifest.contributions[0].cadence = CadenceHint::OnEvent {
            events: vec!["focus_changed".into()],
        };
        let negotiated = host.negotiate_spec(&wrong_cadence).unwrap();
        assert!(negotiated.accepted_contributions.is_empty());
        assert_eq!(
            negotiated.rejected_contributions[0].reason,
            "extension point StatusBarSegment does not support cadence on_event; supported cadences: on_demand,interval"
        );
        assert_eq!(
            CadenceHint::Interval { millis: 1 }.kind(),
            CadenceKind::Interval
        );
        assert_eq!(
            CadenceHint::OnEvent { events: vec![] }.kind(),
            CadenceKind::OnEvent
        );

        for (state, name) in [
            (SupportState::Wired, "wired"),
            (SupportState::SeparateAdapter, "separate_adapter"),
            (SupportState::Reserved, "reserved"),
        ] {
            assert_eq!(state.as_str(), name);
        }
        let statusbar = host.support_for(&ExtensionPoint::StatusBarSegment).unwrap();
        assert_eq!(statusbar.mode_names(), vec!["one_shot", "resident"]);
        assert_eq!(statusbar.cadence_names(), vec!["on_demand", "interval"]);
        assert_eq!(
            statusbar.unavailable_reason(),
            "unsupported extension point StatusBarSegment: not enabled by this host contract"
        );
        let data = host.support_for(&ExtensionPoint::DataSource).unwrap();
        assert_eq!(
            data.unavailable_reason(),
            "unsupported extension point DataSource in the general plugin host: available only through calendar command-account adapter"
        );
    }

    #[test]
    fn runtime_register_cannot_bypass_negotiated_support() {
        let host = current_host_contract();
        let spec = support_spec(
            ExtensionPoint::IssueProvider,
            vec![Capability::new("surface", "provider")],
            PluginMode::Resident,
        );
        let negotiated = host.negotiate_spec(&spec).unwrap();
        let mut runtime = PluginRuntime::new(negotiated);
        let mut forged = spec.manifest.contributions[0].clone();
        forged.extension_point = ExtensionPoint::CiProvider;
        let error = runtime
            .register(PluginId::new("support-test"), forged)
            .unwrap_err();
        assert!(matches!(
            error,
            PluginApiError::UnsupportedExtensionPoint(ref point) if point == "CiProvider"
        ));

        let one_shot_provider = support_spec(
            ExtensionPoint::IssueProvider,
            vec![Capability::new("surface", "provider")],
            PluginMode::OneShot,
        );
        let negotiated = host.negotiate_spec(&one_shot_provider).unwrap();
        let contribution = one_shot_provider.manifest.contributions[0].clone();
        let mut runtime = PluginRuntime::new(negotiated);
        let error = runtime
            .register(PluginId::new("support-test"), contribution)
            .unwrap_err();
        assert!(matches!(
            error,
            PluginApiError::UnsupportedExtensionPoint(ref point) if point == "IssueProvider"
        ));
    }
}

#[cfg(test)]
mod run_timeout_tests {
    use super::*;

    fn spec_with_timeout(timeout_secs: u64) -> PluginSpec {
        let mut spec: PluginSpec =
            toml::from_str(include_str!("../../../examples/plugins/hello/plugin.toml")).unwrap();
        spec.timeout_secs = timeout_secs;
        spec
    }

    #[test]
    fn run_timeout_clamps_to_ceiling_and_floor() {
        assert_eq!(
            spec_with_timeout(0).run_timeout(),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            spec_with_timeout(30).run_timeout(),
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            spec_with_timeout(u64::MAX).run_timeout(),
            std::time::Duration::from_secs(MAX_PLUGIN_TIMEOUT_SECS)
        );
    }
}

#[cfg(test)]
mod native_trust_tests {
    use super::*;

    fn spec_with(capabilities: &[&str], scopes: Vec<crate::control::Scope>) -> PluginSpec {
        let mut spec: PluginSpec =
            toml::from_str(include_str!("../../../examples/plugins/hello/plugin.toml")).unwrap();
        spec.manifest.capabilities = capabilities
            .iter()
            .map(|capability| Capability::parse(capability).unwrap())
            .collect();
        spec.scopes = scopes;
        spec
    }

    #[test]
    fn native_trust_classifies_surface_only_as_ungated() {
        let spec: PluginSpec =
            toml::from_str(include_str!("../../../examples/plugins/hello/plugin.toml")).unwrap();
        assert!(matches!(spec.native_trust(), NativeTrust::Ungated));
    }

    #[test]
    fn background_sync_still_requires_trusted_native() {
        let mut spec = spec_with(&["background:sync"], Vec::new());
        spec.background = true;
        assert_eq!(
            spec.native_trust(),
            NativeTrust::Refused {
                gated_by: vec!["background:sync".into()]
            }
        );
    }

    #[test]
    fn native_trust_refuses_network_capability_without_the_flag() {
        let mut spec = spec_with(&["network:example.com"], Vec::new());
        assert_eq!(
            spec.native_trust(),
            NativeTrust::Refused {
                gated_by: vec!["network:example.com".into()]
            }
        );
        spec.trusted_native = true;
        assert_eq!(spec.native_trust(), NativeTrust::Trusted);
    }

    #[test]
    fn nonempty_scopes_are_gated() {
        let spec = spec_with(&[], vec![crate::control::Scope::Read]);
        assert!(matches!(
            spec.native_trust(),
            NativeTrust::Refused { gated_by } if gated_by == ["scopes:read"]
        ));
    }

    #[test]
    fn trusted_native_defaults_false_when_omitted() {
        let spec: PluginSpec = toml::from_str(
            r#"id = "minimal"
name = "Minimal"
version = "1.0.0"
api = "0.1.0"
capabilities = []
contributions = []
command = ["true"]"#,
        )
        .unwrap();
        assert!(!spec.trusted_native);
    }
}

#[cfg(test)]
mod runtime_quota_tests {
    use super::*;

    fn runtime() -> (PluginRuntime, PluginId, SurfaceId) {
        let plugin = PluginId::new("quota-test");
        let surface = SurfaceId::new("quota-test.surface");
        let contribution = Contribution {
            id: ContributionId::new("quota-test.surface"),
            extension_point: ExtensionPoint::StatusBarSegment,
            label: "quota-test".into(),
            surface: Some(surface.clone()),
            cadence: CadenceHint::OnDemand,
            metadata: Default::default(),
            caps: serde_json::Value::Null,
            chord: None,
        };
        let manifest = NegotiatedManifest {
            api: API_VERSION,
            granted: [
                Capability::new("state", plugin.as_str()),
                Capability::new("surface", "statusbar"),
                Capability::new("notify", "quota-source"),
            ]
            .into_iter()
            .collect(),
            accepted_contributions: vec![contribution],
            supported_extension_points: [ExtensionPoint::StatusBarSegment].into_iter().collect(),
            ..NegotiatedManifest::default()
        };
        (PluginRuntime::new(manifest), plugin, surface)
    }

    fn nested_arrays(count: usize) -> serde_json::Value {
        (0..count).fold(serde_json::Value::Null, |value, _| {
            serde_json::Value::Array(vec![value])
        })
    }

    fn quota(error: PluginApiError) -> bool {
        matches!(error, PluginApiError::QuotaExceeded { .. })
    }

    fn quota_manifest() -> PluginManifest {
        PluginManifest {
            id: PluginId::new("quota-manifest"),
            name: "Quota manifest".into(),
            version: "1".into(),
            api: API_VERSION,
            capabilities: Vec::new(),
            contributions: vec![Contribution {
                id: ContributionId::new("quota.surface"),
                extension_point: ExtensionPoint::StatusBarSegment,
                label: "quota".into(),
                surface: Some(SurfaceId::new("quota.surface")),
                cadence: CadenceHint::OnDemand,
                metadata: Default::default(),
                caps: serde_json::Value::Null,
                chord: None,
            }],
        }
    }

    #[test]
    fn negotiation_bounds_manifest_collection_and_string_sizes() {
        let host = HostContract::new(API_VERSION)
            .with_extension_points([ExtensionPoint::StatusBarSegment]);

        let mut manifest = quota_manifest();
        manifest.contributions = (0..MAX_MANIFEST_CONTRIBUTIONS)
            .map(|index| {
                let mut contribution = manifest.contributions[0].clone();
                contribution.id = ContributionId::new(format!("item-{index}"));
                contribution
            })
            .collect();
        assert!(host.negotiate(&manifest).is_ok());
        manifest
            .contributions
            .push(manifest.contributions[0].clone());
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.contributions[0].metadata = (0..MAX_MANIFEST_METADATA_ENTRIES)
            .map(|index| (format!("key-{index}"), "v".to_string()))
            .collect();
        assert!(host.negotiate(&manifest).is_ok());
        manifest.contributions[0]
            .metadata
            .insert("extra".into(), "v".into());
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.contributions[0].metadata =
            [("k".repeat(MAX_MANIFEST_METADATA_KEY_BYTES), "v".into())]
                .into_iter()
                .collect();
        assert!(host.negotiate(&manifest).is_ok());
        manifest.contributions[0]
            .metadata
            .insert("k".repeat(MAX_MANIFEST_METADATA_KEY_BYTES + 1), "v".into());
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.contributions[0].metadata =
            [("k".into(), "v".repeat(MAX_MANIFEST_METADATA_VALUE_BYTES))]
                .into_iter()
                .collect();
        assert!(host.negotiate(&manifest).is_ok());
        manifest.contributions[0].metadata.insert(
            "k".into(),
            "v".repeat(MAX_MANIFEST_METADATA_VALUE_BYTES + 1),
        );
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.contributions[0].id = ContributionId::new("i".repeat(MAX_PLUGIN_IDENTIFIER_BYTES));
        assert!(host.negotiate(&manifest).is_ok());
        manifest.contributions[0].id =
            ContributionId::new("i".repeat(MAX_PLUGIN_IDENTIFIER_BYTES + 1));
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.contributions[0].label = "l".repeat(MAX_MANIFEST_CONTRIBUTION_LABEL_BYTES);
        assert!(host.negotiate(&manifest).is_ok());
        manifest.contributions[0].label.push('l');
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.contributions[0].chord = Some("c".repeat(MAX_MANIFEST_CONTRIBUTION_CHORD_BYTES));
        assert!(host.negotiate(&manifest).is_ok());
        manifest.contributions[0].chord.as_mut().unwrap().push('c');
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.contributions[0].caps =
            serde_json::Value::String("c".repeat(MAX_MANIFEST_CONTRIBUTION_CAPS_BYTES - 8));
        assert!(host.negotiate(&manifest).is_ok());
        manifest.contributions[0].caps =
            serde_json::Value::String("c".repeat(MAX_MANIFEST_CONTRIBUTION_CAPS_BYTES - 7));
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.id = PluginId::new("p".repeat(MAX_PLUGIN_IDENTIFIER_BYTES));
        manifest.name = "n".repeat(MAX_PLUGIN_IDENTIFIER_BYTES);
        manifest.version = "v".repeat(MAX_PLUGIN_IDENTIFIER_BYTES);
        assert!(host.negotiate(&manifest).is_ok());
        manifest.id = PluginId::new("p".repeat(MAX_PLUGIN_IDENTIFIER_BYTES + 1));
        assert!(quota(host.negotiate(&manifest).unwrap_err()));
        let mut manifest = quota_manifest();
        manifest.name = "n".repeat(MAX_PLUGIN_IDENTIFIER_BYTES + 1);
        assert!(quota(host.negotiate(&manifest).unwrap_err()));
        let mut manifest = quota_manifest();
        manifest.version = "v".repeat(MAX_PLUGIN_IDENTIFIER_BYTES + 1);
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.contributions[0].surface =
            Some(SurfaceId::new("s".repeat(MAX_PLUGIN_IDENTIFIER_BYTES)));
        assert!(host.negotiate(&manifest).is_ok());
        manifest.contributions[0].surface =
            Some(SurfaceId::new("s".repeat(MAX_PLUGIN_IDENTIFIER_BYTES + 1)));
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.capabilities = (0..MAX_MANIFEST_CAPABILITIES)
            .map(|index| Capability::new("cap", index.to_string()))
            .collect();
        assert!(host.negotiate(&manifest).is_ok());
        manifest.capabilities.push(Capability::new("cap", "extra"));
        assert!(quota(host.negotiate(&manifest).unwrap_err()));

        let mut manifest = quota_manifest();
        manifest.capabilities = vec![Capability::new(
            "x",
            "c".repeat(MAX_PLUGIN_IDENTIFIER_BYTES - 2),
        )];
        assert!(host.negotiate(&manifest).is_ok());
        manifest.capabilities[0] =
            Capability::new("x", "c".repeat(MAX_PLUGIN_IDENTIFIER_BYTES - 1));
        assert!(quota(host.negotiate(&manifest).unwrap_err()));
    }

    #[test]
    fn notify_bounds_source_and_message_bytes_at_utf8_safe_byte_limits() {
        let (mut runtime, plugin, _) = runtime();
        assert!(
            runtime
                .notify(
                    plugin.clone(),
                    Alert::new("quota-source", "m".repeat(MAX_ALERT_MESSAGE_BYTES)),
                )
                .is_ok()
        );
        let exact_source = "s".repeat(MAX_ALERT_SOURCE_BYTES);
        runtime
            .manifest
            .granted
            .insert(Capability::new("notify", &exact_source));
        assert!(
            runtime
                .notify(plugin.clone(), Alert::new(&exact_source, "message"),)
                .is_ok()
        );
        assert!(quota(
            runtime
                .notify(
                    plugin.clone(),
                    Alert::new("quota-source", "m".repeat(MAX_ALERT_MESSAGE_BYTES + 1)),
                )
                .unwrap_err()
        ));
        assert!(quota(
            runtime
                .notify(
                    plugin.clone(),
                    Alert::new("s".repeat(MAX_ALERT_SOURCE_BYTES + 1), "message"),
                )
                .unwrap_err()
        ));
        assert!(quota(
            runtime
                .notify(
                    plugin,
                    Alert::new("é".repeat(MAX_ALERT_SOURCE_BYTES / 2 + 1), "message"),
                )
                .unwrap_err()
        ));
    }

    #[test]
    fn subscriptions_are_bounded_per_plugin_and_duplicate_is_idempotent() {
        let (mut runtime, plugin, _) = runtime();
        for index in 0..MAX_PLUGIN_SUBSCRIPTIONS {
            runtime
                .subscribe(plugin.clone(), EventKind::Custom(format!("kind-{index}")))
                .unwrap();
        }
        runtime
            .subscribe(plugin.clone(), EventKind::Custom("kind-0".into()))
            .unwrap();
        assert!(quota(
            runtime
                .subscribe(plugin.clone(), EventKind::Custom("extra".into()))
                .unwrap_err()
        ));
        assert!(
            runtime
                .subscribe(
                    PluginId::new("other-plugin"),
                    EventKind::Custom("extra".into())
                )
                .is_ok()
        );

        assert!(
            runtime
                .subscribe(
                    PluginId::new("another-plugin"),
                    EventKind::Custom("k".repeat(MAX_EVENT_KIND_BYTES)),
                )
                .is_ok()
        );
        assert!(quota(
            runtime
                .subscribe(
                    PluginId::new("third-plugin"),
                    EventKind::Custom("k".repeat(MAX_EVENT_KIND_BYTES + 1)),
                )
                .unwrap_err()
        ));
    }

    #[test]
    fn cached_surfaces_bound_identifier_bytes_and_cardinality() {
        let (mut runtime, plugin, _) = runtime();
        runtime
            .manifest
            .granted
            .insert(Capability::new("surface", "unknown"));
        let exact_surface = SurfaceId::new("s".repeat(MAX_PLUGIN_IDENTIFIER_BYTES));
        runtime
            .update(plugin.clone(), exact_surface, View::line([]))
            .unwrap();
        assert!(quota(
            runtime
                .update(
                    plugin.clone(),
                    SurfaceId::new("s".repeat(MAX_PLUGIN_IDENTIFIER_BYTES + 1)),
                    View::line([]),
                )
                .unwrap_err()
        ));

        for index in 1..MAX_PLUGIN_SURFACES {
            runtime
                .update(
                    plugin.clone(),
                    SurfaceId::new(format!("surface-{index}")),
                    View::line([]),
                )
                .unwrap();
        }
        assert_eq!(runtime.views.surfaces.len(), MAX_PLUGIN_SURFACES);
        assert!(quota(
            runtime
                .update(plugin, SurfaceId::new("one-too-many"), View::line([]))
                .unwrap_err()
        ));
        assert_eq!(runtime.views.surfaces.len(), MAX_PLUGIN_SURFACES);
    }

    #[test]
    fn emitted_custom_event_names_are_bounded() {
        let (mut runtime, plugin, _) = runtime();
        runtime
            .emit(
                plugin.clone(),
                Event::new(
                    EventKind::Custom("k".repeat(MAX_EVENT_KIND_BYTES)),
                    serde_json::Value::Null,
                ),
            )
            .unwrap();
        assert!(quota(
            runtime
                .emit(
                    plugin,
                    Event::new(
                        EventKind::Custom("k".repeat(MAX_EVENT_KIND_BYTES + 1)),
                        serde_json::Value::Null,
                    ),
                )
                .unwrap_err()
        ));
        assert_eq!(runtime.events().len(), 1);
    }

    #[test]
    fn retained_total_bounds_events_with_exact_headroom() {
        let (mut runtime, plugin, _) = runtime();
        let retained_state_value = serde_json::Value::String("s".repeat(60 * 1024));
        for index in 0..17 {
            runtime
                .state_set(
                    plugin.clone(),
                    &index.to_string(),
                    retained_state_value.clone(),
                )
                .unwrap();
        }
        let string_overhead = json_footprint(
            &serde_json::Value::String(String::new()),
            MAX_PLUGIN_JSON_DEPTH,
        )
        .unwrap();
        let maximum_payload =
            serde_json::Value::String("x".repeat(MAX_EVENT_PAYLOAD_BYTES - string_overhead));
        let event_chunk_bytes = MAX_EVENT_PAYLOAD_BYTES + std::mem::size_of::<Event>();
        for _ in
            0..MAX_PLUGIN_RETAINED_BYTES.saturating_sub(runtime.state_bytes) / event_chunk_bytes
        {
            runtime
                .emit(
                    plugin.clone(),
                    Event::new(EventKind::Timer, maximum_payload.clone()),
                )
                .unwrap();
        }
        let before_evicted = runtime.events_evicted();
        let before_len = runtime.events().len();
        let remaining = MAX_PLUGIN_RETAINED_BYTES
            .saturating_sub(runtime.state_bytes)
            .saturating_sub(runtime.event_bytes)
            .saturating_sub(runtime.view_bytes);
        let exact_payload_bytes = remaining
            .saturating_sub(std::mem::size_of::<Event>())
            .saturating_sub(string_overhead);
        assert!(exact_payload_bytes <= MAX_EVENT_PAYLOAD_BYTES - string_overhead);
        let exact_payload = serde_json::Value::String("x".repeat(exact_payload_bytes));
        runtime
            .emit(
                plugin.clone(),
                Event::new(EventKind::Timer, exact_payload.clone()),
            )
            .unwrap();
        assert_eq!(runtime.events().len(), before_len + 1);
        assert_eq!(runtime.events_evicted(), before_evicted);
        assert_eq!(
            runtime.events().last().map(|event| &event.payload),
            Some(&exact_payload)
        );
        runtime
            .state_set(plugin.clone(), "0", serde_json::Value::String("x".into()))
            .unwrap();
        assert_eq!(
            runtime.state_get(plugin, "0").unwrap(),
            Some(serde_json::Value::String("x".into()))
        );
    }

    #[test]
    fn full_event_budget_does_not_lock_out_views_or_state() {
        let (mut runtime, plugin, surface) = runtime();
        let string_overhead = json_footprint(
            &serde_json::Value::String(String::new()),
            MAX_PLUGIN_JSON_DEPTH,
        )
        .unwrap();
        let payload =
            serde_json::Value::String("x".repeat(MAX_EVENT_PAYLOAD_BYTES - string_overhead));
        let event_bytes = std::mem::size_of::<Event>() + MAX_EVENT_PAYLOAD_BYTES;
        let count = MAX_PLUGIN_RETAINED_BYTES / event_bytes;
        for _ in 0..count {
            runtime
                .emit(
                    plugin.clone(),
                    Event::new(EventKind::Timer, payload.clone()),
                )
                .unwrap();
        }
        let evicted_before = runtime.events_evicted();
        runtime
            .update(plugin.clone(), surface.clone(), View::line([]))
            .unwrap();
        runtime
            .state_set(plugin.clone(), "alive", serde_json::Value::Bool(true))
            .unwrap();
        assert!(runtime.view(&surface).is_some());
        assert_eq!(
            runtime.state_get(plugin.clone(), "alive").unwrap(),
            Some(serde_json::Value::Bool(true))
        );
        runtime
            .emit(plugin, Event::new(EventKind::Timer, payload))
            .unwrap();
        assert!(runtime.events_evicted() > evicted_before);
        assert_eq!(
            runtime.events().last().map(|event| &event.kind),
            Some(&EventKind::Timer)
        );
    }

    #[test]
    fn retained_total_bounds_all_cached_views_and_allows_replacement() {
        let plugin = PluginId::new("view-quota");
        let accepted_contributions = (0..MAX_MANIFEST_CONTRIBUTIONS)
            .map(|index| Contribution {
                id: ContributionId::new(format!("view-{index}")),
                extension_point: ExtensionPoint::StatusBarSegment,
                label: "view".into(),
                surface: Some(SurfaceId::new(format!("view.surface.{index}"))),
                cadence: CadenceHint::OnDemand,
                metadata: Default::default(),
                caps: serde_json::Value::Null,
                chord: None,
            })
            .collect();
        let manifest = NegotiatedManifest {
            api: API_VERSION,
            granted: [Capability::new("surface", "statusbar")]
                .into_iter()
                .collect(),
            accepted_contributions,
            supported_extension_points: [ExtensionPoint::StatusBarSegment].into_iter().collect(),
            ..NegotiatedManifest::default()
        };
        let mut runtime = PluginRuntime::new(manifest);
        let view_with_text =
            |text_bytes| View::line([Span::styled("v".repeat(text_bytes), StyleRole::Default)]);
        for index in 0..MAX_MANIFEST_CONTRIBUTIONS - 1 {
            runtime
                .update(
                    plugin.clone(),
                    SurfaceId::new(format!("view.surface.{index}")),
                    view_with_text(MAX_VIEW_TEXT_BYTES),
                )
                .unwrap();
        }
        assert!(
            runtime
                .update(
                    plugin.clone(),
                    SurfaceId::new("view.surface.0"),
                    view_with_text(MAX_VIEW_TEXT_BYTES),
                )
                .is_ok()
        );
        let last_surface =
            SurfaceId::new(format!("view.surface.{}", MAX_MANIFEST_CONTRIBUTIONS - 1));
        let view_overhead = std::mem::size_of::<SurfaceId>()
            + last_surface.as_str().len()
            + std::mem::size_of::<(View, bool)>()
            + std::mem::size_of::<View>()
            + std::mem::size_of::<Vec<Span>>()
            + std::mem::size_of::<Span>();
        let exact_text_bytes = MAX_PLUGIN_RETAINED_BYTES
            .saturating_sub(runtime.view_bytes)
            .saturating_sub(view_overhead);
        assert!(exact_text_bytes <= MAX_VIEW_TEXT_BYTES);
        let exact_view = view_with_text(exact_text_bytes);
        assert!(
            runtime
                .update(plugin.clone(), last_surface.clone(), exact_view.clone())
                .is_ok()
        );
        assert!(quota(
            runtime
                .update(
                    plugin,
                    last_surface.clone(),
                    view_with_text(exact_text_bytes + 1)
                )
                .unwrap_err()
        ));
        assert_eq!(runtime.view(&last_surface), Some(&exact_view));
    }

    #[test]
    fn quota_error_display_uses_units_only_for_byte_measurements() {
        assert_eq!(
            quota_error("view rows", 257, MAX_VIEW_ROWS).to_string(),
            "plugin quota exceeded: view rows (257 > 256)"
        );
        assert_eq!(
            quota_error("state value bytes", 70_000, MAX_STATE_VALUE_BYTES).to_string(),
            "plugin quota exceeded: state value bytes (70000 > 65536)"
        );
    }

    #[test]
    fn state_set_rejects_oversized_value_and_keeps_previous() {
        let (mut runtime, plugin, _) = runtime();
        runtime
            .state_set(plugin.clone(), "k", serde_json::json!(1))
            .unwrap();
        let oversized = serde_json::Value::String("x".repeat(MAX_STATE_VALUE_BYTES + 1));
        assert!(quota(
            runtime
                .state_set(plugin.clone(), "k", oversized)
                .unwrap_err()
        ));
        assert_eq!(
            runtime.state_get(plugin, "k").unwrap(),
            Some(serde_json::json!(1))
        );
    }

    #[test]
    fn state_set_rejects_deep_json_and_accepts_at_limit() {
        let (mut runtime, plugin, _) = runtime();
        assert!(quota(
            runtime
                .state_set(
                    plugin.clone(),
                    "deep",
                    nested_arrays(MAX_PLUGIN_JSON_DEPTH + 1),
                )
                .unwrap_err()
        ));
        assert!(
            runtime
                .state_set(plugin, "limit", nested_arrays(MAX_PLUGIN_JSON_DEPTH))
                .is_ok()
        );
    }

    #[test]
    fn state_set_caps_key_count_but_allows_overwrite() {
        let (mut runtime, plugin, _) = runtime();
        for index in 0..MAX_STATE_KEYS {
            runtime
                .state_set(plugin.clone(), &index.to_string(), serde_json::Value::Null)
                .unwrap();
        }
        assert!(quota(
            runtime
                .state_set(plugin.clone(), "extra", serde_json::Value::Null)
                .unwrap_err()
        ));
        assert!(
            runtime
                .state_set(plugin, "0", serde_json::Value::Bool(true))
                .is_ok()
        );
    }

    #[test]
    fn state_set_caps_total_bytes_and_replacement_releases_space() {
        let (mut runtime, plugin, _) = runtime();
        let large = serde_json::Value::String("x".repeat(60 * 1024));
        for index in 0..17 {
            runtime
                .state_set(plugin.clone(), &index.to_string(), large.clone())
                .unwrap();
        }
        assert!(quota(
            runtime
                .state_set(plugin.clone(), "crossing", large.clone())
                .unwrap_err()
        ));
        runtime
            .state_set(plugin.clone(), "0", serde_json::Value::Null)
            .unwrap();
        assert!(runtime.state_set(plugin, "after-replace", large).is_ok());
    }

    #[test]
    fn state_set_rejects_long_key() {
        let (mut runtime, plugin, _) = runtime();
        let key = "k".repeat(MAX_STATE_KEY_BYTES + 1);
        assert!(quota(
            runtime
                .state_set(plugin, &key, serde_json::Value::Null)
                .unwrap_err()
        ));
    }

    #[test]
    fn emit_retention_is_bounded_and_counts_evictions() {
        let (mut runtime, plugin, _) = runtime();
        for index in 0..10_000 {
            runtime
                .emit(
                    plugin.clone(),
                    Event::new(EventKind::Timer, serde_json::json!(index)),
                )
                .unwrap();
        }
        assert!(runtime.events().len() <= MAX_RETAINED_EVENTS);
        assert_eq!(
            runtime.events().last().map(|event| &event.payload),
            Some(&serde_json::json!(9_999))
        );
        assert_eq!(
            runtime.events_evicted(),
            10_000 - runtime.events().len() as u64
        );
    }

    #[test]
    fn emit_rejects_oversized_and_deep_payloads() {
        let (mut runtime, plugin, _) = runtime();
        let oversized = serde_json::Value::String("x".repeat(MAX_EVENT_PAYLOAD_BYTES));
        assert!(quota(
            runtime
                .emit(plugin.clone(), Event::new(EventKind::Timer, oversized))
                .unwrap_err()
        ));
        assert!(quota(
            runtime
                .emit(
                    plugin,
                    Event::new(EventKind::Timer, nested_arrays(MAX_PLUGIN_JSON_DEPTH + 1)),
                )
                .unwrap_err()
        ));
    }

    #[test]
    fn update_rejects_oversized_views_and_keeps_cached_view() {
        let (mut runtime, plugin, surface) = runtime();
        let first = View::line([Span::styled("first", StyleRole::Default)]);
        runtime
            .update(plugin.clone(), surface.clone(), first.clone())
            .unwrap();
        let too_many_rows = View::multi((0..MAX_VIEW_ROWS + 1).map(|_| vec![]));
        assert!(matches!(
            runtime.update(plugin.clone(), surface.clone(), too_many_rows),
            Err(PluginApiError::QuotaExceeded { .. })
        ));
        assert_eq!(runtime.view(&surface), Some(&first));

        let too_many_spans =
            View::line((0..MAX_VIEW_SPANS + 1).map(|_| Span::styled("", StyleRole::Default)));
        assert!(matches!(
            runtime.update(plugin.clone(), surface.clone(), too_many_spans),
            Err(PluginApiError::QuotaExceeded { .. })
        ));
        let too_much_text = View::line([Span::slotted(
            "x".repeat(MAX_VIEW_TEXT_BYTES),
            StyleRole::Default,
            "slot",
        )]);
        assert!(matches!(
            runtime.update(plugin, surface.clone(), too_much_text),
            Err(PluginApiError::QuotaExceeded { .. })
        ));
        assert_eq!(runtime.view(&surface), Some(&first));
    }

    #[test]
    fn json_footprint_obeys_depth_and_counts_string_bytes() {
        assert!(
            json_footprint(&nested_arrays(MAX_PLUGIN_JSON_DEPTH), MAX_PLUGIN_JSON_DEPTH).is_ok()
        );
        assert_eq!(
            json_footprint(
                &nested_arrays(MAX_PLUGIN_JSON_DEPTH + 1),
                MAX_PLUGIN_JSON_DEPTH
            ),
            Err(QuotaBreach::Depth)
        );
        assert!(
            json_footprint(&serde_json::json!("longer"), MAX_PLUGIN_JSON_DEPTH).unwrap()
                > json_footprint(&serde_json::json!("x"), MAX_PLUGIN_JSON_DEPTH).unwrap()
        );
        assert!(
            json_footprint(
                &serde_json::json!({"key": [true, 1, null]}),
                MAX_PLUGIN_JSON_DEPTH
            )
            .is_ok()
        );
    }
}
