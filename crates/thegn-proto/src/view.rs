//! The daemon-published view model: named, revisioned topics a frontend draws
//! its chrome from, and the client-side cache that folds them.
//!
//! Every frontend (the terminal UI, the graphical and web clients, the CLI)
//! reads the same topics from the same stream, so none of them polls a list
//! endpoint or reaches around the control API for chrome data. This module is
//! the **pure** half of that contract — no I/O, no clock, no runtime — so it
//! compiles for `wasm32-unknown-unknown` like the rest of `thegn-proto`:
//!
//! - [`TopicId`] names a topic. Unknown topics are representable
//!   ([`TopicId::Unknown`]) so a newer daemon's topic never breaks an older
//!   client's decoder.
//! - The typed bodies ([`SessionsView`], [`WorktreesView`], [`PanelView`],
//!   [`StatusView`]) default every field and tolerate unknown enum variants, so
//!   a body written by a newer daemon still parses. A body that would not fit
//!   one wire frame is cut down by [`encode_fitting`] and flagged
//!   `truncated`, never sent oversize.
//! - [`ViewCache`] applies the three frames
//!   ([`EventFrame::ViewSnapshot`], [`EventFrame::ViewDelta`],
//!   [`EventFrame::ViewGone`]) and reports
//!   [`ViewOutcome::NeedsResubscribe`] when a delta's `base_rev` is not the
//!   revision the client holds, or its `epoch` or `incarnation` is not the
//!   one the held body came from.
//!
//! # Revision rule
//!
//! Each topic has a revision that starts at 1 and rises by one every time its
//! body changes. A snapshot carries the current revision and replaces whatever
//! the client holds. A delta carries `base_rev` (the revision it was computed
//! against) and `rev`; the client applies it only when `base_rev` equals the
//! revision it holds. In v1 a delta carries the **whole new body**, so applying
//! one is a replace; the `base_rev` check is kept so row-level patches can
//! arrive later without a protocol change.
//!
//! The service delivers the **latest value** of each topic to each subscriber,
//! not every intermediate one: a subscriber that is slow sees `rev` jump, and
//! `base_rev` is the revision *that subscriber* last received. Nothing is
//! lost, because every body is whole.
//!
//! # Identity: epoch and incarnation
//!
//! Revisions restart whenever a topic is created again, and on a daemon
//! restart, so a bare revision cannot order frames across either. Every frame
//! therefore carries `epoch` (one value per daemon instance) and `incarnation`
//! (one per life of the topic inside it). A client that sees either change
//! drops what it holds for the topic and takes the snapshot that follows. A
//! snapshot may be `stale`: the daemon's last persisted body, served at once
//! while the live one is being built.

use std::collections::{BTreeMap, HashMap, HashSet};

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::control_dto::{SessionInfo, WorktreeInfo};
use crate::control_wire::{EventFrame, MAX_WIRE_PAYLOAD};

pub use crate::features::{
    FEATURE_CALENDAR_V1, FEATURE_CONTAINERS_V1, FEATURE_NOTIFICATIONS_V1, FEATURE_PIPELINE_V1,
    FEATURE_PLUGINS_V1, FEATURE_REVIEW_V1, FEATURE_SHARES_V1, FEATURE_SIDEBAR_V1, FEATURE_VIEWS_V1,
};

/// Body schema number carried by every snapshot. Bumped only when an existing
/// field changes meaning; additive fields never bump it.
pub const VIEW_SCHEMA: u32 = 1;

/// Longest accepted topic string.
pub const MAX_TOPIC_LEN: usize = 2048;

/// Most topics one connection may hold at once.
pub const MAX_TOPICS_PER_CONNECTION: usize = 64;
/// Most distinct month topics one connection may hold at once.
pub const MAX_CALENDAR_TOPICS_PER_CONNECTION: usize = 12;

/// Largest body [`encode_fitting`] produces: one wire frame minus headroom for
/// the frame's own JSON header (topic, revisions) and the tag/length prefix.
pub const MAX_VIEW_BODY: usize = MAX_WIRE_PAYLOAD - 8 * 1024;

/// What a body shrinks to when no amount of trimming makes it fit. It is
/// deliberately **not** a valid body of any view type: [`ViewData::parse`]
/// reads it as [`ViewData::Truncated`], so a client can never mistake a cut
/// panel for an empty one.
pub const TRUNCATED_BODY: &str = r#"{"state":"truncated"}"#;

/// Longest `detail` a [`Section::Unavailable`] carries (a provider's stderr or
/// a git error can be arbitrarily large, and one oversized string must not
/// blank a whole panel).
pub const MAX_SECTION_DETAIL: usize = 2048;

// --- topics ------------------------------------------------------------------

/// The name of one view topic.
///
/// Wire form is a string: `sessions`, `worktrees`, `status`, `config`, `weather`,
/// `metrics`, `usage`, `notifications`, `pipeline`, `shares`, `lead`, `containers`, `plugins`, `calendar:<yyyy-mm>`, `sidebar`, or `panel:<worktree id>:<section>`. Anything else (including a
/// malformed `panel:` topic) is [`TopicId::Unknown`] and keeps its raw text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TopicId {
    /// The daemon's session registry.
    Sessions,
    /// Worktrees registered with the daemon.
    Worktrees,
    /// One worktree's panel sections: git, pull request, CI.
    /// Legacy whole-panel spelling; the service resolves this path against its
    /// in-memory registered worktree table before admitting it.
    Panel(String),
    /// One section of a registered worktree's panel, addressed by stable id.
    PanelSection {
        worktree: String,
        section: PanelSection,
    },
    /// Ordered sidebar detail.
    Sidebar,
    /// Daemon identity and counters.
    Status,
    /// The weather reading for the service's configured location.
    Weather,
    /// The latest scrape of the service's `[metrics]` targets.
    Metrics,
    /// AI-account rate-limit windows and model-proxy spend.
    Usage,
    /// The signed-in user's notification inbox.
    Notifications,
    /// The daemon's normal keybinding overrides.
    Config,
    /// One month of the signed-in user's calendar.
    Calendar { year: i32, month: u32 },
    /// The agent pipeline board.
    Pipeline,
    /// Open ingress shares and port forwards (contains sensitive URLs).
    Shares,
    /// Containers running on the service host (the System tab's Sandbox
    /// section).
    Containers,
    /// The Lead's status: state, approvals, lanes, last action.
    Lead,
    /// Plugin runtime counters and status-bar segments.
    Plugins,
    /// A topic this build does not know (forward compatibility).
    Unknown(String),
}

impl TopicId {
    /// Parse a wire topic. Never fails: a string that names no known topic
    /// becomes [`TopicId::Unknown`].
    pub fn parse(raw: &str) -> TopicId {
        if raw.len() > MAX_TOPIC_LEN {
            return TopicId::Unknown(raw.to_owned());
        }
        match raw {
            "sessions" => TopicId::Sessions,
            "worktrees" => TopicId::Worktrees,
            "status" => TopicId::Status,
            "weather" => TopicId::Weather,
            "metrics" => TopicId::Metrics,
            "usage" => TopicId::Usage,
            "notifications" => TopicId::Notifications,
            "config" => TopicId::Config,
            _ if raw.strip_prefix("calendar:").is_some() => {
                let month = raw.strip_prefix("calendar:").unwrap_or_default();
                let bytes = month.as_bytes();
                if bytes.len() == 7
                    && bytes[4] == b'-'
                    && bytes[..4].iter().all(u8::is_ascii_digit)
                    && bytes[5..].iter().all(u8::is_ascii_digit)
                {
                    let year = month[..4].parse::<i32>();
                    let number = month[5..].parse::<u32>();
                    match (year, number) {
                        (Ok(year @ 1..=9999), Ok(month @ 1..=12)) => {
                            TopicId::Calendar { year, month }
                        }
                        _ => TopicId::Unknown(raw.to_owned()),
                    }
                } else {
                    TopicId::Unknown(raw.to_owned())
                }
            }
            "pipeline" => TopicId::Pipeline,
            "shares" => TopicId::Shares,
            "containers" => TopicId::Containers,
            "lead" => TopicId::Lead,
            "plugins" => TopicId::Plugins,
            "sidebar" => TopicId::Sidebar,
            _ => match raw.strip_prefix("panel:") {
                Some(suffix) if suffix.starts_with("wt_") => {
                    let mut parts = suffix.split(':');
                    let id = parts.next().unwrap_or_default();
                    let section = parts.next().and_then(PanelSection::parse);
                    match (id.len() == 19, parts.next(), section) {
                        (true, None, Some(section))
                            if id[3..].bytes().all(|b| b.is_ascii_hexdigit()) =>
                        {
                            TopicId::PanelSection {
                                worktree: id.to_owned(),
                                section,
                            }
                        }
                        _ => TopicId::Unknown(raw.to_owned()),
                    }
                }
                Some(suffix) => match percent_decode(suffix) {
                    // One spelling per worktree: `panel:/a/b`, `panel:/a/b/` and
                    // `panel:/a/./b` are the same topic, and a path that climbs
                    // (`..`) is no topic at all.
                    Some(path) if !path.is_empty() => match canonical_path(&path) {
                        Some(path) => TopicId::Panel(path),
                        None => TopicId::Unknown(raw.to_owned()),
                    },
                    _ => TopicId::Unknown(raw.to_owned()),
                },
                None => TopicId::Unknown(raw.to_owned()),
            },
        }
    }

    /// The canonical wire string. `parse(t.wire()) == t` for every topic.
    pub fn wire(&self) -> String {
        match self {
            TopicId::Sessions => "sessions".into(),
            TopicId::Worktrees => "worktrees".into(),
            TopicId::Status => "status".into(),
            TopicId::Weather => "weather".into(),
            TopicId::Metrics => "metrics".into(),
            TopicId::Usage => "usage".into(),
            TopicId::Notifications => "notifications".into(),
            TopicId::Config => "config".into(),
            TopicId::Calendar { year, month } => format!("calendar:{year:04}-{month:02}"),
            TopicId::Pipeline => "pipeline".into(),
            TopicId::Shares => "shares".into(),
            TopicId::Containers => "containers".into(),
            TopicId::Lead => "lead".into(),
            TopicId::Plugins => "plugins".into(),
            TopicId::Sidebar => "sidebar".into(),
            TopicId::Panel(path) => format!("panel:{}", percent_encode(path)),
            TopicId::PanelSection { worktree, section } => {
                format!("panel:{worktree}:{}", section.as_str())
            }
            TopicId::Unknown(raw) => raw.clone(),
        }
    }

    /// This topic in its one canonical spelling (a `panel:` path normalised as
    /// [`TopicId::parse`] does; every other topic is already canonical). Apply
    /// it to any topic built by hand before using it as a key.
    #[must_use]
    pub fn canonical(&self) -> TopicId {
        match self {
            TopicId::Panel(path) => {
                TopicId::Panel(canonical_path(path).unwrap_or_else(|| path.clone()))
            }
            other => other.clone(),
        }
    }

    /// The topic's kind name, without any parameter.
    pub fn kind(&self) -> &str {
        match self {
            TopicId::Sessions => "sessions",
            TopicId::Worktrees => "worktrees",
            TopicId::Status => "status",
            TopicId::Weather => "weather",
            TopicId::Metrics => "metrics",
            TopicId::Usage => "usage",
            TopicId::Notifications => "notifications",
            TopicId::Config => "config",
            TopicId::Calendar { .. } => "calendar",
            TopicId::Pipeline => "pipeline",
            TopicId::Shares => "shares",
            TopicId::Containers => "containers",
            TopicId::Lead => "lead",
            TopicId::Plugins => "plugins",
            TopicId::Sidebar => "sidebar",
            TopicId::Panel(_) => "panel",
            TopicId::PanelSection { .. } => "panel",
            TopicId::Unknown(raw) => raw.split(':').next().unwrap_or(raw),
        }
    }

    /// The worktree a `panel:` topic is about.
    pub fn worktree(&self) -> Option<&str> {
        match self {
            TopicId::Panel(path) => Some(path),
            TopicId::PanelSection { worktree, .. } => Some(worktree),
            _ => None,
        }
    }

    /// The selected panel section, if this is a section topic.
    pub fn panel_section(&self) -> Option<PanelSection> {
        match self {
            TopicId::Panel(_) => Some(PanelSection::Git),
            TopicId::PanelSection { section, .. } => Some(*section),
            _ => None,
        }
    }

    /// Whether this build knows the topic.
    pub fn is_known(&self) -> bool {
        !matches!(self, TopicId::Unknown(_))
    }
}

/// A separately paced panel data source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PanelSection {
    Git,
    Pr,
    Review,
    Ci,
}

impl PanelSection {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "git" => Some(Self::Git),
            "pr" => Some(Self::Pr),
            "review" => Some(Self::Review),
            "ci" => Some(Self::Ci),
            _ => None,
        }
    }
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Pr => "pr",
            Self::Review => "review",
            Self::Ci => "ci",
        }
    }
}

impl std::fmt::Display for TopicId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.wire())
    }
}

impl Serialize for TopicId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.wire())
    }
}

impl<'de> Deserialize<'de> for TopicId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Ok(TopicId::parse(&raw))
    }
}

impl JsonSchema for TopicId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "TopicId".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "A view topic: `sessions`, `worktrees`, `status`, `config`, `weather`, `metrics`, `usage`, `notifications`, `pipeline`, `shares`, `containers`, `plugins`, `calendar:<yyyy-mm>` or `panel:<percent-encoded worktree path>`; any other string is an unknown topic."
        })
    }
}

/// Lexically normalise an absolute Unix path: drop empty and `.` components
/// and a trailing slash. `None` when it climbs with `..` or holds a NUL. A path
/// that is not absolute is returned unchanged (the service refuses it as not
/// registered): this is a spelling rule, not a security check.
fn canonical_path(path: &str) -> Option<String> {
    if path.contains('\0') {
        return None;
    }
    if !path.starts_with('/') {
        return Some(path.to_owned());
    }
    let mut out = String::with_capacity(path.len());
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            part => {
                out.push('/');
                out.push_str(part);
            }
        }
    }
    if out.is_empty() {
        out.push('/');
    }
    Some(out)
}

/// Percent-encode everything but RFC 3986 unreserved bytes, so a path is one
/// URL path segment and one `panel:` topic suffix.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(char::from(b"0123456789ABCDEF"[usize::from(byte >> 4)]));
            out.push(char::from(b"0123456789ABCDEF"[usize::from(byte & 15)]));
        }
    }
    out
}

/// Inverse of [`percent_encode`]; `None` on a malformed escape or non-UTF-8.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex(*bytes.get(i + 1)?)?;
            let lo = hex(*bytes.get(i + 2)?)?;
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// --- client commands -----------------------------------------------------------

/// A JSON text message a client sends on the view stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ViewCommand {
    /// Start (or restart) delivery. Subscribing to a topic already held sends
    /// a fresh snapshot, which is how a client resynchronises.
    Subscribe { topics: Vec<TopicId> },
    /// Stop delivery. The server sends nothing further for these topics.
    Unsubscribe { topics: Vec<TopicId> },
    /// Ask for a fresh build of held topics whose source changes with time
    /// (weather, usage, metrics). Paced by the topic's registry row, so a
    /// client may send it freely; a topic that follows events is unaffected.
    /// The result arrives as an ordinary frame, if the body changed.
    Refresh { topics: Vec<TopicId> },
}

/// `GET /v1/views/{topic}`: the current body of one topic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ViewReply {
    pub topic: TopicId,
    /// The daemon instance this answer came from (the `epoch` of its frames).
    #[serde(default)]
    pub epoch: u64,
    /// The topic's incarnation when it is being streamed; `0` for a one-shot
    /// read of a topic nobody subscribes to.
    #[serde(default)]
    pub incarnation: u64,
    /// The topic's revision when it is being streamed to a subscriber; `0` for
    /// a one-shot read of a topic nobody subscribes to (there is no stream to
    /// order against).
    #[serde(default)]
    pub rev: u64,
    #[serde(default)]
    pub schema: u32,
    /// A persisted warm body that is being refreshed in the background.
    #[serde(default)]
    pub stale: bool,
    /// When that persisted body was written (Unix ms): present only with
    /// `stale`, and only when the writer recorded a time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_since_ms: Option<u64>,
    /// The body, typed by the topic (see [`ViewData`]).
    #[serde(default)]
    pub body: serde_json::Value,
}

// --- typed bodies ----------------------------------------------------------------

/// `sessions`: the daemon's session registry, including recently finished
/// sessions (they carry `exited_at_ms`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SessionsView {
    pub sessions: Vec<SessionInfo>,
    /// Rows were dropped to fit one wire frame.
    pub truncated: bool,
}

/// `worktrees`: every worktree registered with the daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WorktreesView {
    pub worktrees: Vec<WorktreeInfo>,
    /// Rows were dropped to fit one wire frame.
    pub truncated: bool,
}

/// One section of a panel: the data, or the reason there is none, so a client
/// never has to interpret an HTTP status code.
///
/// Wire form is adjacently tagged: `{"state":"ready","value":…}`,
/// `{"state":"not_configured"}`, `{"state":"unavailable","value":{"detail":…}}`.
/// Decoding is hand-written ([`Deserialize`] below) so that any `state` this
/// build does not know reads as [`Section::Unknown`] **whatever it carries** — a
/// derived decoder fails on an unknown state that has a `value`, which would
/// make the whole body malformed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum Section<T> {
    /// The section's data.
    Ready(T),
    /// Nothing to show and nothing to configure here: no pull request is
    /// known for the worktree, or no CI provider resolves for it.
    #[default]
    NotConfigured,
    /// The data could not be read right now.
    Unavailable { detail: String },
    /// A state a newer daemon introduced.
    Unknown,
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Section<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        #[derive(Deserialize)]
        struct Raw {
            state: String,
            #[serde(default)]
            value: Option<serde_json::Value>,
        }
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Detail {
            detail: String,
        }

        let Raw { state, value } = Raw::deserialize(deserializer)?;
        match state.as_str() {
            "ready" => {
                let value = value.ok_or_else(|| D::Error::missing_field("value"))?;
                serde_json::from_value(value)
                    .map(Section::Ready)
                    .map_err(D::Error::custom)
            }
            "not_configured" => Ok(Section::NotConfigured),
            "unavailable" => {
                let Detail { detail } = match value {
                    Some(value) => serde_json::from_value(value).map_err(D::Error::custom)?,
                    None => Detail::default(),
                };
                Ok(Section::Unavailable { detail })
            }
            _ => Ok(Section::Unknown),
        }
    }
}

impl<T> Section<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Section::Ready(value) => Some(value),
            _ => None,
        }
    }

    /// An unavailable section whose `detail` is cut to at most
    /// [`MAX_SECTION_DETAIL`] bytes (at a character boundary) plus an ellipsis,
    /// so an error text of any size fits.
    pub fn unavailable(detail: impl Into<String>) -> Self {
        let mut detail = detail.into();
        if detail.len() > MAX_SECTION_DETAIL {
            let mut end = MAX_SECTION_DETAIL;
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
            detail.push('…');
        }
        Section::Unavailable { detail }
    }
}

/// One changed file in a worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct GitFileView {
    pub path: String,
    /// Porcelain-style two-letter code (`"M "`, `" M"`, `"??"`, ...).
    pub code: String,
    /// The file's worktree blob id (`git hash-object`), the `expected_blob` a
    /// `git.discard` of this row must echo. Empty when the file has none
    /// (deleted, a directory, a symlink, past the first 200 rows).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub blob: String,
}

/// A worktree's changed files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct GitStatusView {
    pub files: Vec<GitFileView>,
    pub truncated: bool,
    /// The tree id of the staged index (`git write-tree`) when the file list
    /// was read; absent when it could not be computed (an unmerged index, a
    /// remote worktree with no bridge). `git.commit`'s `expected_index_tree`
    /// takes this value, so a commit lands only on the index the caller saw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_tree: Option<String>,
}

/// A worktree's cached pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PrView {
    pub number: u64,
    pub title: String,
    pub branch: String,
    /// Forge state word: `OPEN`, `CLOSED` or `MERGED`.
    pub state: String,
    pub url: String,
    pub is_draft: bool,
    /// Unix seconds the cached row was fetched at.
    pub fetched_at: i64,
}

/// A CI run's outcome class. Unknown values from a newer daemon read as
/// [`CiRunState::Unknown`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CiRunState {
    Pending,
    Running,
    Pass,
    Fail,
    Cancelled,
    Skipped,
    #[default]
    #[serde(other)]
    Unknown,
}

/// One CI run of a worktree's branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CiRunView {
    pub id: String,
    pub name: String,
    pub title: String,
    pub event: String,
    pub branch: String,
    pub sha: String,
    pub state: CiRunState,
    pub url: String,
    pub run_number: Option<u64>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Job identifiers supplied by the provider for this run.
    #[serde(default)]
    pub jobs: Vec<CiJobView>,
    /// Whether the provider permits re-running this run in its current state.
    #[serde(default)]
    pub can_rerun: bool,
    /// Whether the provider permits canceling this run in its current state.
    #[serde(default)]
    pub can_cancel: bool,
}

/// One provider job identifier and its currently available controls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CiJobView {
    pub id: String,
    pub name: String,
    pub state: CiRunState,
    pub can_rerun: bool,
    pub can_cancel: bool,
}

/// A worktree's CI history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CiView {
    pub runs: Vec<CiRunView>,
    /// `cache`, `provider` or `stale-cache`.
    pub source: String,
    pub fetched_at: i64,
    /// Why a cached list was served after a failed provider read.
    pub stale_reason: Option<String>,
    pub truncated: bool,
    /// Provider capability flags apply to the run and job identifiers above.
    #[serde(default)]
    pub caps: crate::control_dto::CiControlCaps,
}

/// `panel:<worktree>`: the sections of one worktree's panel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PanelView {
    pub worktree: String,
    pub git: Section<GitStatusView>,
    pub pr: Section<PrView>,
    pub ci: Section<CiView>,
    pub truncated: bool,
}

/// One PR badge in the typed sidebar body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SidebarPrView {
    pub number: u64,
    pub state: String,
}

/// One workspace that sidebar rows index into, sent once instead of repeating
/// its labels on every row. A truncated body can keep entries whose rows were
/// all cut.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SidebarWorkspaceView {
    pub repo_root: String,
    pub name: String,
    pub kind: String,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// One row in the typed sidebar body, already in manual order.
///
/// Fields at their default are left off the wire so a large fleet fits one
/// frame. `tab_name`, `repo_root` and `workspace_slug` stay on every row:
/// clients that predate [`SidebarView::workspaces`] build the tree from them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SidebarWorktreeView {
    pub id: String,
    pub path: String,
    /// Index into [`SidebarView::workspaces`]; absent from older daemons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<u32>,
    pub workspace_slug: String,
    /// Sent only by older daemons; read it through
    /// [`SidebarView::workspace_of`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub workspace_name: String,
    /// Sent only by older daemons; read it through
    /// [`SidebarView::workspace_of`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub workspace_kind: String,
    /// Persistent tab identity used to activate the worktree in an existing
    /// session, which can differ from `{workspace_slug}/{branch}` for legacy
    /// branch names.
    pub tab_name: String,
    /// Owning workspace root and branch identity, used to place the row in
    /// the client-side tree and construct its existing activation target.
    pub repo_root: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub branch: String,
    /// Remote-location descriptor; empty for a local worktree.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub location: String,
    /// Existing workspace environment selection and observed sandbox badge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_profile: Option<String>,
    /// A provider environment pin that resolved to local content.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub env_degraded: bool,
    /// A local checkout outside thegn's managed roots and not filed by the user.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub dirty: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub ahead: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub behind: u32,
    /// Dirty/ahead/behind are not read yet (cold cache); the zeros above mean
    /// "unknown", not "clean". A later frame clears it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub git_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<SidebarPrView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ci: Option<String>,
    /// Activity tier, omitted until the daemon has an authoritative value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Pins are per-client preferences and are not sent by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

/// One sidebar folder in manual order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SidebarFolderView {
    pub repo_root: String,
    pub name: String,
    pub folder_id: i64,
    pub position: i64,
}

/// `sidebar`: ordered worktree detail plus folders and configured templates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SidebarView {
    /// Workspaces the rows index into. Empty from older daemons.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<SidebarWorkspaceView>,
    pub worktrees: Vec<SidebarWorktreeView>,
    pub folders: Vec<SidebarFolderView>,
    pub templates: Vec<String>,
    /// Rows were dropped to fit one wire frame.
    pub truncated: bool,
}

impl SidebarView {
    /// The (display name, kind) of the workspace that owns `row`, from the
    /// table or, for a body from an older daemon, from the row itself.
    pub fn workspace_of<'a>(&'a self, row: &'a SidebarWorktreeView) -> (&'a str, &'a str) {
        row.workspace
            .and_then(|index| self.workspaces.get(index as usize))
            .map_or(
                (row.workspace_name.as_str(), row.workspace_kind.as_str()),
                |workspace| (workspace.name.as_str(), workspace.kind.as_str()),
            )
    }
}

/// One forecast day of a [`WeatherReading`]. `hi`/`lo` are already in the
/// reading's units. `date` is `YYYY-MM-DD`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ForecastDayView {
    pub date: String,
    pub hi: f32,
    pub lo: f32,
    pub sky: SkyView,
}

/// The condition class a provider's code collapses to. Unknown values from a
/// newer daemon read as [`SkyView::Unknown`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SkyView {
    Clear,
    Partly,
    Cloudy,
    Fog,
    Rain,
    Snow,
    Storm,
    Wind,
    #[default]
    #[serde(other)]
    Unknown,
}

/// The measurement system of a [`WeatherReading`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnitsView {
    #[default]
    Metric,
    Imperial,
    /// A measurement system a newer daemon added; shown as metric.
    #[serde(other)]
    Unknown,
}

/// One weather reading. The JSON shape is `thegn_core::weather::WeatherSnapshot`
/// field for field (the service caches that type and publishes it), so the two
/// convert by a serde round trip; a host test pins every `Sky` variant.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WeatherReading {
    /// Provider kind token, e.g. `wttr_in`.
    pub provider: String,
    /// Provider-reported display name; may be empty.
    pub place: String,
    pub sky: SkyView,
    pub description: String,
    pub temp: f32,
    pub feels_like: f32,
    pub hi: f32,
    pub lo: f32,
    pub humidity_pct: u8,
    /// km/h (metric) or mph (imperial).
    pub wind: f32,
    pub units: UnitsView,
    /// Unix seconds the reading was fetched at.
    pub fetched_at: i64,
    pub forecast: Vec<ForecastDayView>,
}

/// `weather`: the reading for the location the service is configured with. A
/// workspace fact (the location and the provider live in the service's config),
/// served to every client; `reading` is `None` while weather is off, before the
/// first reading exists, or when nothing could be fetched.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WeatherView {
    pub reading: Option<WeatherReading>,
    pub truncated: bool,
}

/// One metric sample of a [`MetricTargetView`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct MetricSampleView {
    pub name: String,
    pub value: f64,
    pub labels: BTreeMap<String, String>,
}

/// A scrape target's health. Unknown values from a newer daemon read as
/// [`MetricHealthView::Error`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MetricHealthView {
    /// The last scrape succeeded.
    Up,
    /// The last scrape failed but an earlier one succeeded: the samples are the
    /// last good ones.
    Stale,
    /// No scrape has succeeded.
    #[default]
    #[serde(other)]
    Error,
}

/// One scrape target's latest state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct MetricTargetView {
    pub name: String,
    /// The URL scraped, or `$ <argv>` for a command collector.
    pub url: String,
    /// Latest samples, already filtered to the target's allowlist.
    pub samples: Vec<MetricSampleView>,
    pub health: MetricHealthView,
    /// Why the last scrape failed.
    pub error: Option<String>,
}

/// `metrics`: the latest scrape of every configured target, taken on the
/// service host (the endpoints are workspace services).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct MetricsView {
    pub targets: Vec<MetricTargetView>,
    pub truncated: bool,
}

/// One rate-limit window of a [`UsageAccountView`] (a 5-hour session, a weekly
/// cap, ...).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct UsageWindowView {
    /// Short display label: `session`, `weekly`, `5h`, `7d`.
    pub label: String,
    /// Share of the limit consumed, `0.0` to `100.0`.
    pub used_percent: f32,
    /// Unix seconds the window resets at; `None` when unknown.
    pub resets_at: Option<i64>,
    /// The window's own length in minutes, when the provider states it.
    pub window_minutes: Option<u32>,
    /// Provider-declared scope; absent in snapshots written before this field.
    pub scope: Option<UsageWindowScopeView>,
}

/// Whether a usage window applies to every model or a scoped model. A scope a
/// newer daemon adds reads as [`UsageWindowScopeView::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageWindowScopeView {
    General,
    ModelScoped,
    /// Not named by this build; consumers treat it like an absent scope.
    #[serde(other)]
    Unknown,
}

/// Whether an account's usage is known. Unknown values from a newer daemon read
/// as [`UsageStateView::Unavailable`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UsageStateView {
    /// Windows are populated and current.
    Ok,
    /// A gather is in flight.
    Loading,
    /// No credentials, disabled, unreadable or unparseable: `note` says why.
    #[default]
    #[serde(other)]
    Unavailable,
}

/// Cumulative token counters a harness reports for itself (Codex does; Claude
/// does not).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct UsageTokenTotalsView {
    pub input: u64,
    pub cached_input: u64,
    pub output: u64,
    pub reasoning_output: u64,
    pub total: u64,
}

/// One tracked account's usage. A workspace fact that is also personal data
/// (email, organization, credential home), hence the topic is `user_level`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct UsageAccountView {
    /// Provider id: `claude`, `codex`, `antigravity`.
    pub provider: String,
    /// Human label for the row.
    pub account_label: String,
    /// Plan tier when known (`max`, `pro`, ...).
    pub plan: Option<String>,
    /// Windows to draw (empty unless `state` is `ok`).
    pub windows: Vec<UsageWindowView>,
    pub state: UsageStateView,
    /// When the provider last answered, epoch seconds.
    pub fetched_at: Option<i64>,
    /// When thegn last tried to read the account, epoch seconds.
    pub observed_at: Option<i64>,
    /// The windows are from an earlier successful read.
    pub stale: bool,
    /// Why the account is unavailable (`not logged in`, ...).
    pub note: Option<String>,
    /// The structured reason behind `note`.
    pub reason: UsageReasonView,
    /// Stable identity of the login: dedupes rows reached by two paths and keys
    /// the history map.
    pub key: String,
    pub email: Option<String>,
    pub org: Option<String>,
    pub seat_tier: Option<String>,
    pub rate_limit_tier: Option<String>,
    /// The credential home the row was read from, as a (lossy) path string.
    pub home: Option<String>,
    pub tokens: Option<UsageTokenTotalsView>,
}

/// Why an account's live usage could not be read (mirrors the daemon's
/// `UsageReason`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum UsageReasonView {
    ConsentOff,
    SignedOut,
    SessionExpired,
    RateLimited {
        retry_after: Option<String>,
    },
    Unreachable,
    Http {
        status: u16,
    },
    NotInstalled,
    NoSessions,
    Other {
        message: String,
    },
    /// No reason recorded (an older daemon, or the account is fine).
    #[default]
    #[serde(other)]
    None,
}

/// One history sample of a window's `used_percent`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct UsageSamplePoint {
    /// Unix seconds the sample was taken at.
    pub at: i64,
    pub used_percent: f32,
}

/// Token counts of one transcript bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct TranscriptTokensView {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub thinking: u64,
}

/// The host-wide transcript token rollup, bucketed by day, model and project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct UsageTokensView {
    /// `YYYY-MM-DD` to totals.
    pub by_day: BTreeMap<String, TranscriptTokensView>,
    pub by_model: BTreeMap<String, TranscriptTokensView>,
    pub by_project: BTreeMap<String, TranscriptTokensView>,
    pub total: TranscriptTokensView,
    /// Distinct API responses counted.
    pub records: u64,
    /// Transcript files the scan had to leave out: the totals are a floor when
    /// this is not zero.
    pub skipped: u64,
}

/// Aggregated model-proxy stats for one grouping key (or the grand total).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProxyAggView {
    pub requests: u64,
    pub ok: u64,
    pub failed: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cost_usd: f64,
    pub duration_p50_ms: i64,
    pub duration_p95_ms: i64,
    pub avg_ttfb_ms: i64,
    pub tokens_per_sec: f64,
    pub last_tokens_per_sec: Option<f64>,
}

/// A [`ProxyAggView`] with its grouping key.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProxyNamedAggView {
    pub name: String,
    #[serde(flatten)]
    pub agg: ProxyAggView,
}

/// Seven days of model-proxy spend, from the proxy's audit tables.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ProxySpendView {
    pub totals: ProxyAggView,
    pub by_backend: Vec<ProxyNamedAggView>,
    pub by_route: Vec<ProxyNamedAggView>,
    pub by_scope: Vec<ProxyNamedAggView>,
}

/// `usage`: AI-account rate-limit windows plus model-proxy spend, gathered on
/// the service host (the credentials and the proxy's audit tables are the
/// service's). `[usage] poll_interval_secs` paces the gather; a poll that finds
/// nothing new still publishes (`gathered_at` moves), because the alert state
/// machine that consumes the topic is driven by elapsed time, not only by
/// changed numbers. Alert delivery (toast, inbox) is a client act and happens
/// in the client, from this data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct UsageView {
    /// One entry per tracked account, in display order.
    pub accounts: Vec<UsageAccountView>,
    /// Recent samples per window, oldest first, keyed
    /// `<account key>#<window label>`.
    pub history: BTreeMap<String, Vec<UsageSamplePoint>>,
    /// The transcript token rollup; `None` until the first (hourly) scan has
    /// finished, or when `[usage] token_rollups` is off.
    pub tokens: Option<UsageTokensView>,
    /// Model-proxy spend; `None` when the proxy is disabled or has no rows.
    pub proxy_spend: Option<ProxySpendView>,
    /// Unix seconds the accounts were gathered at.
    pub gathered_at: i64,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ReviewCommentView {
    pub id: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ReviewSubmissionView {
    pub author: String,
    pub state: String,
    pub body: String,
    pub submitted_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ReviewThreadView {
    pub id: String,
    pub path: String,
    pub line: Option<u64>,
    pub resolved: bool,
    pub comments: Vec<ReviewCommentView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ReviewView {
    pub base: String,
    pub head_oid: String,
    pub mergeability: Option<String>,
    pub labels: Vec<String>,
    pub body: Option<String>,
    pub reviews: Vec<ReviewSubmissionView>,
    pub comments: Vec<ReviewCommentView>,
    pub threads: Vec<ReviewThreadView>,
    pub conversation_fetched_at: i64,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct NotificationViewItem {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub worktree: Option<String>,
    pub repo: Option<String>,
    pub url: Option<String>,
    pub created_at: i64,
    pub read: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct NotificationsView {
    pub items: Vec<NotificationViewItem>,
    pub unread: u32,
    pub truncated: bool,
}

/// One configured world-clock zone. Clients evaluate the zone against their
/// own clock so the displayed times stay aligned with the device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CalendarClockZone {
    pub label: String,
    pub zone: String,
    pub format: String,
    pub show_date: bool,
    pub is_home: bool,
    /// Minutes east of UTC in this zone at the moment the body was built. A
    /// client with no time-zone database shows `its UTC clock + this` and keeps
    /// it correct with the two fields below.
    pub utc_offset_minutes: i32,
    /// UTC epoch ms of the next offset change (a DST transition) inside the
    /// next 35 days; `None` when there is none. A client switches offsets at
    /// this instant and re-subscribes or refreshes before the horizon ends.
    pub next_transition_at_ms: Option<i64>,
    /// The offset in minutes east of UTC from `next_transition_at_ms` on.
    pub offset_after_minutes: Option<i32>,
}

/// An event's boundaries resolved by the service (`CalendarDayView.events[]`
/// objects carry one as their `when` key), so a thin client needs no tz
/// database to bucket by day or print agenda times in the display (home) zone.
///
/// **All-day events** are marked by `all_day: true`: their dates are floating
/// calendar dates that no zone shifts, both minutes are `0`, and `end_date` is
/// EXCLUSIVE (the day after the last day, as in RFC 5545). `start_utc_ms` is
/// that date's midnight in the display zone. Timed events carry the UTC
/// instants and the local date + minute-of-day in the display zone, correct
/// across DST (a 09:00 event is minute 540 on both sides of a change).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CalendarEventWhen {
    pub all_day: bool,
    /// UTC epoch ms; `None` if the boundary could not be resolved.
    pub start_utc_ms: Option<i64>,
    pub end_utc_ms: Option<i64>,
    /// `YYYY-MM-DD` in the display zone.
    pub start_date: String,
    /// Minutes since local midnight in the display zone.
    pub start_minute: u32,
    pub end_date: String,
    pub end_minute: u32,
}

/// Events occupying one date in the requested calendar grid.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CalendarDayView {
    /// ISO date in the configured home zone.
    pub date: String,
    /// Serialized `thegn_core::calendar::CalEvent` values, each with one extra
    /// key, `when` ([`CalendarEventWhen`]), the service's zone math for the
    /// display zone. The calendar model remains owned by the host/core; this
    /// wire envelope keeps proto acyclic.
    pub events: Vec<serde_json::Value>,
}

/// The configured inputs and cached events needed to draw one month overlay.
/// Reminder offsets are event data; firing at-most-once reminders remains a
/// service responsibility, separate from this read-only body.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CalendarView {
    pub year: i32,
    pub month: u32,
    pub grid_start: String,
    pub grid_end: String,
    pub week_start: String,
    pub show_week_numbers: bool,
    pub six_weeks: bool,
    pub show_agenda: bool,
    pub agenda_rows: usize,
    pub show_markers: bool,
    pub has_sources: bool,
    pub home_zone: String,
    /// The home (display) zone's offset, as `CalendarClockZone` carries for
    /// each clock. "Today" is NOT a server fact: a client computes it from its
    /// own clock plus this offset (and the transition fields), which is why
    /// the body holds no clock reading.
    pub home_utc_offset_minutes: i32,
    pub home_next_transition_at_ms: Option<i64>,
    pub home_offset_after_minutes: Option<i32>,
    pub reminders_enabled: bool,
    pub default_reminder_minutes: Vec<u32>,
    pub clocks: Vec<CalendarClockZone>,
    pub days: Vec<CalendarDayView>,
    pub error: Option<String>,
    pub truncated: bool,
}

/// One agent dispatch row shown by the pipeline board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PipelineRowView {
    pub id: i64,
    pub stage: String,
    pub status: String,
    pub issue: String,
    pub worktree: String,
    pub worktree_path: String,
    pub agent: String,
    pub dispatched_at_ms: i64,
    /// Deprecated and always empty from the daemon: an elapsed time is the
    /// CLIENT's to derive from `dispatched_at_ms` and its own clock. The daemon
    /// re-publishes a pipeline body only when a row changes; a server-rendered
    /// age would force a body per tick.
    pub age: String,
    pub session_id: Option<String>,
}

/// Read-only pipeline board data, using the daemon's bounded dispatch roster.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PipelineView {
    pub rows: Vec<PipelineRowView>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct LeadMeterView {
    pub used: u32,
    pub limit: u32,
}

/// The daemon's current Lead status and bounded activity facts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct LeadStatusView {
    pub configured: bool,
    pub login: bool,
    pub listener: bool,
    /// LeadState token: not_started|idle|working|waiting_on_you|paused|unknown|error.
    pub state: String,
    pub paused: Option<bool>,
    pub tab_sessions: u32,
    pub headless_running: bool,
    pub in_flight_until: Option<i64>,
    pub approvals: Option<u32>,
    pub first_request: Option<String>,
    pub lanes: Option<LeadMeterView>,
    pub automation_lanes: Option<u32>,
    pub spawns: Option<LeadMeterView>,
    pub last: Option<String>,
    pub last_at: Option<i64>,
    pub error: Option<String>,
    pub token_ttl_secs: u64,
    pub truncated: bool,
}

/// One live share or port forward visible in the TUI's open-shares overlay.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ShareViewItem {
    /// `share` for an ingress share, `forward` for an automatic port forward.
    pub kind: String,
    /// Local port for shares, container-to-host port mapping for forwards.
    pub target: String,
    pub url: Option<String>,
    /// Unix milliseconds when known; current stores do not record an expiry.
    pub expires_at_ms: Option<i64>,
    pub worktree: String,
    /// The stored lifecycle state of a share (`starting`, `up`, `stopping`,
    /// `failed`, `unknown`). Empty for a forward and for an older service.
    pub state: String,
    /// The share provider id (`bore`, `frp`, `tailscale`, `iroh`). Empty for a
    /// forward and for an older service.
    pub provider: String,
    /// Whether the service itself supervises this share, so it stays up after
    /// every client has gone. `false` for one a client process owns.
    pub service_owned: bool,
    /// Why a `failed` service share failed. Empty otherwise.
    pub error: String,
}

/// Open ingress shares and port forwards. This is user-level because URLs may
/// contain credentials or private access tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SharesView {
    pub items: Vec<ShareViewItem>,
    pub truncated: bool,
}

/// One container on the service host, as the Sandbox section lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ContainerViewItem {
    pub name: String,
    pub image: String,
    /// The engine's status text (`Up 3 minutes`, `Exited (0) …`).
    pub status: String,
    /// Whether thegn owns the container (its name carries thegn's prefix).
    /// Foreign containers are listed read-only.
    pub ours: bool,
    /// The container engine that reported it (`docker`, `podman`, …).
    pub backend: String,
}

/// `containers`: the containers running on the service host, thegn-owned
/// first. Workspace data: it describes the machine the service runs on, so a
/// remote client sees the service host's estate, never its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ContainersView {
    pub items: Vec<ContainerViewItem>,
    pub truncated: bool,
}

/// Longest status-bar segment text the `plugins` topic carries, in bytes.
pub const MAX_PLUGIN_SEGMENT_BYTES: usize = 160;
/// Most status-bar segments the `plugins` topic carries.
pub const MAX_PLUGIN_SEGMENTS: usize = 32;

/// One plugin's runtime counters, as the `plugins` topic carries them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PluginCountersView {
    pub plugin: String,
    pub in_flight: u64,
    pub rejected: u64,
    pub timed_out: u64,
    pub lost: u64,
    pub queue_drops: u64,
    pub coalesced: u64,
    pub sched_skipped: u64,
    pub sched_overloaded: u64,
}

/// One plugin-contributed status-bar segment: the contribution's label and the
/// plain text it currently shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PluginSegmentView {
    /// The contributing plugin's id.
    pub plugin: String,
    /// The contribution's declared label.
    pub label: String,
    /// The segment's text, at most [`MAX_PLUGIN_SEGMENT_BYTES`] bytes.
    pub text: String,
}

/// `plugins`: the plugin runtime's counters and status-bar segments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PluginsView {
    /// Whether a plugin runtime has published anything.
    pub published: bool,
    /// Whether that runtime is still running. Segments of a runtime that is
    /// gone are dropped rather than shown stale.
    pub live: bool,
    pub rows: Vec<PluginCountersView>,
    /// In stable (plugin id, contribution) order.
    pub segments: Vec<PluginSegmentView>,
    pub truncated: bool,
}

/// `status`: daemon identity and counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct StatusView {
    pub daemon_version: String,
    pub daemon_id: String,
    /// Live sessions (finished-but-retained ones are not counted).
    pub session_count: u32,
    /// Whether the daemon still admits new sessions.
    pub accepting: bool,
    /// Control wire protocol version.
    pub proto: u32,
    /// `Hello.features` this daemon advertises.
    pub features: Vec<String>,
    /// Last and next run of each self-throttled maintenance pass the daemon has
    /// started since it booted. A pass that has not run yet is absent.
    pub maintenance: Vec<MaintenancePassView>,
    pub truncated: bool,
}

/// The version of the [`ConfigView`] sections this build writes and reads.
///
/// Within a version a section only gains fields. No field ever changes its
/// type: that would make the whole body undecodable for an older client. A
/// change of meaning raises the section's version, and a client treats a
/// version it does not know as "not served".
pub const CONFIG_SECTION_VERSION: u32 = 1;

/// The daemon's resolved `[theme]`: the preset or user theme with
/// `[theme.colors]`, `[theme.hues]`, `accent` and `focus_border` applied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigThemeView {
    /// [`CONFIG_SECTION_VERSION`]; 0 when the daemon does not send the section.
    pub version: u32,
    /// The selected preset or user theme name.
    pub preset: String,
    /// Every palette color as `R;G;B`, by token name (see
    /// [`crate::theme::Palette::tokens`]).
    pub tokens: BTreeMap<String, String>,
}

impl ConfigThemeView {
    /// The section for `palette`, selected as `preset`.
    pub fn from_palette(preset: &str, palette: &crate::theme::Palette) -> Self {
        Self {
            version: CONFIG_SECTION_VERSION,
            preset: preset.to_owned(),
            tokens: palette.tokens(),
        }
    }

    /// The palette the section describes, or `None` when the daemon sent no
    /// theme this build understands. A missing or malformed token keeps the
    /// named preset's color (the default palette's for a user theme).
    pub fn palette(&self) -> Option<crate::theme::Palette> {
        if self.version != CONFIG_SECTION_VERSION {
            return None;
        }
        let mut base = crate::theme::preset(&self.preset).unwrap_or_default();
        crate::theme::extend_palette(&mut base);
        Some(base.with_tokens(&self.tokens))
    }
}

/// Selection and clipboard behavior, from `[clipboard]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigInputView {
    pub copy_on_select: bool,
    /// The terminal UI's OSC 52 consent. It covers that seat only: a client
    /// must not enable its own clipboard writes from it.
    pub allow_pane_writes: bool,
    pub word_separators: String,
}

/// Which optional events raise a toast.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigToastView {
    /// `[stats.alerts] toast`.
    pub stats_alerts: bool,
}

/// Search Everywhere limits and sources, from `[palette]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigPaletteView {
    pub content_max_results: u64,
    pub file_max_results: u64,
    pub symbol_max_results: u64,
    pub content_search_hidden: bool,
    pub atuin_history: bool,
}

/// Spacing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigDensityView {
    /// `[theme] pane_padding`: cells on each side of a pane's content.
    pub pane_padding: u16,
}

/// Animation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigMotionView {
    /// `[theme] mascot_motion`: `blink` or `still`.
    pub mascot: String,
}

/// The presentation settings a client may follow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigUiView {
    /// [`CONFIG_SECTION_VERSION`]; 0 when the daemon does not send the section.
    pub version: u32,
    pub input: ConfigInputView,
    pub toast: ConfigToastView,
    pub palette: ConfigPaletteView,
    pub density: ConfigDensityView,
    pub motion: ConfigMotionView,
}

/// Reserved for the bar and panel layout. Version 0 until it carries any.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigLayoutView {
    pub version: u32,
}

/// The client-relevant projection of the daemon's effective configuration:
/// normal action-to-chord bindings plus versioned sections. Each body replaces
/// the previous projection, so omitted actions return to the client's fallback
/// bindings.

/// One self-throttled maintenance pass (provider reaper, DB maintenance) in the daemon process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct MaintenancePassView {
    pub name: String,
    /// Unix ms the last pass started.
    pub last_run_ms: i64,
    /// Earliest unix ms the next pass may start.
    pub next_run_ms: i64,
    pub in_flight: bool,
}

/// Full normal action-to-chord projection from the daemon's effective
/// configuration. Each body replaces the previous projection, so omitted
/// actions return to the client's fallback bindings, while its versioned
/// sections carry presentation settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ConfigView {
    pub keybinds: std::collections::BTreeMap<String, String>,
    /// Ordered normal binding layers, lowest precedence first. Empty on older
    /// daemons; clients then use `keybinds` as the legacy flattened view.
    #[serde(default)]
    pub keybind_layers: Vec<std::collections::BTreeMap<String, String>>,
    /// Normal binding layers for each registered worktree, keyed by its stable
    /// worktree id. Each stack is profile → global → workspace → repository.
    #[serde(default)]
    pub worktree_keybind_layers:
        std::collections::BTreeMap<String, Vec<std::collections::BTreeMap<String, String>>>,
    /// Rises by one with every reload of the daemon's own configuration that
    /// changed this projection. Starts at 1 and restarts with the daemon; 0 on
    /// older daemons.
    pub generation: u64,
    pub theme: ConfigThemeView,
    pub ui: ConfigUiView,
    pub layout: ConfigLayoutView,
}

// --- fitting a body into one frame ----------------------------------------------------

/// A view body that can be cut down to fit one wire frame.
pub trait ViewBody: Serialize {
    /// Drop about half of the body's rows. `false` when there is nothing left
    /// to drop.
    fn shrink(&mut self) -> bool;
    /// Record that rows were dropped.
    fn mark_truncated(&mut self);
}

fn halve<T>(rows: &mut Vec<T>) -> bool {
    if rows.is_empty() {
        return false;
    }
    rows.truncate(rows.len() / 2);
    true
}

fn halve_text(value: &mut String) -> bool {
    if value.is_empty() {
        return false;
    }
    let mut end = value.len() / 2;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    true
}

impl ViewBody for SessionsView {
    fn shrink(&mut self) -> bool {
        halve(&mut self.sessions)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for WorktreesView {
    fn shrink(&mut self) -> bool {
        halve(&mut self.worktrees)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for SidebarView {
    fn shrink(&mut self) -> bool {
        halve(&mut self.worktrees) || halve(&mut self.folders) || halve(&mut self.templates)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for PanelView {
    fn shrink(&mut self) -> bool {
        let mut shrunk = false;
        if let Section::Ready(git) = &mut self.git {
            shrunk |= halve(&mut git.files);
            git.truncated |= shrunk;
        }
        if let Section::Ready(ci) = &mut self.ci {
            let cut = halve(&mut ci.runs);
            ci.truncated |= cut;
            shrunk |= cut;
        }
        shrunk
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for WeatherView {
    fn shrink(&mut self) -> bool {
        self.reading
            .as_mut()
            .is_some_and(|reading| halve(&mut reading.forecast))
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for MetricsView {
    fn shrink(&mut self) -> bool {
        let mut cut = false;
        for target in &mut self.targets {
            cut |= halve(&mut target.samples);
        }
        cut || halve(&mut self.targets)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for UsageView {
    /// Cut order: history points, then whole history, then the transcript
    /// buckets, then the proxy breakdowns, then accounts. The accounts and
    /// their windows are what the badge draws, so they go last.
    fn shrink(&mut self) -> bool {
        let mut cut = false;
        for points in self.history.values_mut() {
            cut |= halve(points);
        }
        if cut {
            return true;
        }
        if !self.history.is_empty() {
            self.history.clear();
            return true;
        }
        if let Some(tokens) = &mut self.tokens
            && (!tokens.by_day.is_empty()
                || !tokens.by_model.is_empty()
                || !tokens.by_project.is_empty())
        {
            tokens.by_day.clear();
            tokens.by_model.clear();
            tokens.by_project.clear();
            return true;
        }
        if let Some(spend) = &mut self.proxy_spend {
            let mut cut = halve(&mut spend.by_backend);
            cut |= halve(&mut spend.by_route);
            cut |= halve(&mut spend.by_scope);
            if cut {
                return true;
            }
        }
        halve(&mut self.accounts)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for PipelineView {
    fn shrink(&mut self) -> bool {
        halve(&mut self.rows)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for LeadStatusView {
    fn shrink(&mut self) -> bool {
        self.first_request.take().is_some() || self.last.take().is_some()
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for SharesView {
    fn shrink(&mut self) -> bool {
        halve(&mut self.items)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for ContainersView {
    fn shrink(&mut self) -> bool {
        halve(&mut self.items)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for PluginsView {
    fn shrink(&mut self) -> bool {
        // Segments are what a client draws; give up counters first.
        halve(&mut self.rows) || halve(&mut self.segments)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for ReviewView {
    fn shrink(&mut self) -> bool {
        let mut cut = false;
        for thread in &mut self.threads {
            cut |= halve(&mut thread.comments);
        }
        for comment in &mut self.comments {
            cut |= halve_text(&mut comment.body);
        }
        for review in &mut self.reviews {
            cut |= halve_text(&mut review.body);
        }
        if cut {
            return true;
        }
        halve(&mut self.threads)
            || halve(&mut self.comments)
            || halve(&mut self.reviews)
            || halve(&mut self.labels)
            || self.body.as_mut().is_some_and(halve_text)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for NotificationsView {
    fn shrink(&mut self) -> bool {
        let mut cut = false;
        for item in &mut self.items {
            cut |= halve_text(&mut item.body);
            cut |= halve_text(&mut item.title);
        }
        cut || halve(&mut self.items)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for CalendarView {
    fn shrink(&mut self) -> bool {
        for day in &mut self.days {
            if halve(&mut day.events) {
                return true;
            }
        }
        halve(&mut self.days)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for StatusView {
    fn shrink(&mut self) -> bool {
        halve(&mut self.features) || halve(&mut self.maintenance)
    }
    fn mark_truncated(&mut self) {
        self.truncated = true;
    }
}

impl ViewBody for ConfigView {
    fn shrink(&mut self) -> bool {
        false
    }

    fn mark_truncated(&mut self) {}
}

/// Serialize `body`, cutting rows (and flagging `truncated`) until it fits
/// [`MAX_VIEW_BODY`]. Falls back to [`TRUNCATED_BODY`] when nothing is left to
/// cut, so the result is always a valid body that fits one frame.
pub fn encode_fitting<T: ViewBody>(mut body: T) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&body).unwrap_or_default();
    while bytes.len() > MAX_VIEW_BODY || bytes.is_empty() {
        if !body.shrink() {
            return TRUNCATED_BODY.as_bytes().to_vec();
        }
        body.mark_truncated();
        bytes = serde_json::to_vec(&body).unwrap_or_default();
    }
    bytes
}

// --- decoded bodies -----------------------------------------------------------------------

/// A parsed body, typed by its topic.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewData {
    Sessions(SessionsView),
    Worktrees(WorktreesView),
    Panel(PanelView),
    PanelGit(Section<GitStatusView>),
    PanelPr(Section<PrView>),
    PanelCi(Section<CiView>),
    PanelReview(ReviewView),
    Sidebar(SidebarView),
    Status(StatusView),
    Weather(WeatherView),
    Metrics(MetricsView),
    Usage(UsageView),
    Notifications(NotificationsView),
    Config(ConfigView),
    Calendar(CalendarView),
    Pipeline(PipelineView),
    Shares(SharesView),
    Containers(ContainersView),
    Lead(LeadStatusView),
    Plugins(PluginsView),
    /// The service could not fit the body into one frame even after cutting
    /// rows ([`TRUNCATED_BODY`]). Distinct from an empty body: draw "too large",
    /// not "nothing here".
    Truncated,
    /// The body for this topic and stamp could not be decoded. Keep this
    /// marker in the cache so callers can explain that the app needs updating.
    Malformed,
    /// A topic this build does not know: the raw JSON.
    Unknown(serde_json::Value),
}

impl ViewData {
    /// Parse `body` as `topic`'s type. `None` when it is not valid JSON for
    /// that type. The [`TRUNCATED_BODY`] marker parses as
    /// [`ViewData::Truncated`] for every topic.
    pub fn parse(topic: &TopicId, body: &[u8]) -> Option<ViewData> {
        fn typed<T: DeserializeOwned>(body: &[u8]) -> Option<T> {
            serde_json::from_slice(body).ok()
        }
        if body == TRUNCATED_BODY.as_bytes() {
            return Some(ViewData::Truncated);
        }
        Some(match topic {
            TopicId::Sessions => ViewData::Sessions(typed(body)?),
            TopicId::Worktrees => ViewData::Worktrees(typed(body)?),
            TopicId::Panel(_) => ViewData::Panel(typed(body)?),
            TopicId::PanelSection {
                section: PanelSection::Git,
                ..
            } => ViewData::PanelGit(typed(body)?),
            TopicId::PanelSection {
                section: PanelSection::Pr,
                ..
            } => ViewData::PanelPr(typed(body)?),
            TopicId::PanelSection {
                section: PanelSection::Review,
                ..
            } => ViewData::PanelReview(typed(body)?),
            TopicId::PanelSection {
                section: PanelSection::Ci,
                ..
            } => ViewData::PanelCi(typed(body)?),
            TopicId::Sidebar => ViewData::Sidebar(typed(body)?),
            TopicId::Status => ViewData::Status(typed(body)?),
            TopicId::Weather => ViewData::Weather(typed(body)?),
            TopicId::Metrics => ViewData::Metrics(typed(body)?),
            TopicId::Usage => ViewData::Usage(typed(body)?),
            TopicId::Notifications => ViewData::Notifications(typed(body)?),
            TopicId::Config => ViewData::Config(typed(body)?),
            TopicId::Calendar { .. } => ViewData::Calendar(typed(body)?),
            TopicId::Pipeline => ViewData::Pipeline(typed(body)?),
            TopicId::Shares => ViewData::Shares(typed(body)?),
            TopicId::Containers => ViewData::Containers(typed(body)?),
            TopicId::Lead => ViewData::Lead(typed(body)?),
            TopicId::Plugins => ViewData::Plugins(typed(body)?),
            TopicId::Unknown(_) => ViewData::Unknown(typed(body)?),
        })
    }
}

// --- the client cache --------------------------------------------------------------------------

/// What applying one frame did.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewOutcome {
    /// The topic's data changed; read it from the cache.
    Updated(TopicId),
    /// The server ended the topic (it is gone, or this client may not read
    /// it); the cache no longer holds it.
    Removed(TopicId),
    /// A delta did not follow the revision held (or no snapshot was held):
    /// send a subscribe for the topic to get a fresh snapshot.
    NeedsResubscribe(TopicId),
    /// Nothing to do: not a view frame, a stale or repeated delta, or a delta
    /// for a topic already awaiting its snapshot.
    Ignored,
    /// The body was not valid for its topic; the malformed marker is held and
    /// the client may request one replacement snapshot.
    Malformed(TopicId),
    /// The same malformed body stamp was already seen; do not request it
    /// again.
    MalformedHeld(TopicId),
}

/// Where a held body came from.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stamp {
    epoch: u64,
    incarnation: u64,
    rev: u64,
    schema: u32,
    /// Served from the service's persisted copy, or held across a reconnect:
    /// still drawn, but not yet confirmed by a live frame.
    stale: bool,
    /// When the persisted copy was written (Unix ms), if the daemon said.
    stale_since_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    stamp: Stamp,
    data: ViewData,
}

/// Client-side state of every subscribed topic.
#[derive(Debug, Clone, Default)]
pub struct ViewCache {
    topics: HashMap<TopicId, Entry>,
    malformed: HashMap<TopicId, Stamp>,
    /// Topics whose delta chain broke; deltas are ignored until a snapshot.
    awaiting_snapshot: HashSet<TopicId>,
}

impl ViewCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The parsed body of `topic`.
    pub fn get(&self, topic: &TopicId) -> Option<&ViewData> {
        self.topics.get(topic).map(|e| &e.data)
    }

    /// The revision held for `topic`.
    pub fn rev(&self, topic: &TopicId) -> Option<u64> {
        self.topics.get(topic).map(|e| e.stamp.rev)
    }

    /// The schema number of the snapshot or delta last applied to `topic`.
    pub fn schema(&self, topic: &TopicId) -> Option<u32> {
        self.topics.get(topic).map(|e| e.stamp.schema)
    }

    /// The daemon instance the held body of `topic` came from.
    pub fn epoch(&self, topic: &TopicId) -> Option<u64> {
        self.topics.get(topic).map(|e| e.stamp.epoch)
    }

    /// The topic incarnation the held body of `topic` came from.
    pub fn incarnation(&self, topic: &TopicId) -> Option<u64> {
        self.topics.get(topic).map(|e| e.stamp.incarnation)
    }

    /// Whether the held body of `topic` is unconfirmed: a persisted copy the
    /// service served before its live build, or data kept across a reconnect.
    pub fn is_stale(&self, topic: &TopicId) -> Option<bool> {
        self.topics.get(topic).map(|e| e.stamp.stale)
    }

    /// When the persisted copy held for `topic` was written (Unix ms): `Some`
    /// only while it is stale and the daemon recorded a time, so a client can
    /// say "as of ...". `None` for a live body, a body kept across a
    /// reconnect, and a copy whose writer left no time.
    pub fn stale_since_ms(&self, topic: &TopicId) -> Option<u64> {
        self.topics
            .get(topic)
            .filter(|e| e.stamp.stale)
            .and_then(|e| e.stamp.stale_since_ms)
    }

    /// Mark everything held as stale: the connection dropped, and the data may
    /// be from a daemon that has since restarted. A snapshot of the new
    /// connection replaces each entry (and clears the mark).
    pub fn mark_stale(&mut self) {
        for entry in self.topics.values_mut() {
            entry.stamp.stale = true;
        }
    }

    pub fn sessions(&self) -> Option<&SessionsView> {
        match self.get(&TopicId::Sessions)? {
            ViewData::Sessions(v) => Some(v),
            _ => None,
        }
    }

    pub fn worktrees(&self) -> Option<&WorktreesView> {
        match self.get(&TopicId::Worktrees)? {
            ViewData::Worktrees(v) => Some(v),
            _ => None,
        }
    }

    pub fn sidebar(&self) -> Option<&SidebarView> {
        match self.get(&TopicId::Sidebar)? {
            ViewData::Sidebar(v) => Some(v),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<&StatusView> {
        match self.get(&TopicId::Status)? {
            ViewData::Status(v) => Some(v),
            _ => None,
        }
    }

    pub fn metrics(&self) -> Option<&MetricsView> {
        match self.get(&TopicId::Metrics)? {
            ViewData::Metrics(v) => Some(v),
            _ => None,
        }
    }

    pub fn usage(&self) -> Option<&UsageView> {
        match self.get(&TopicId::Usage)? {
            ViewData::Usage(v) => Some(v),
            _ => None,
        }
    }

    pub fn lead(&self) -> Option<&LeadStatusView> {
        match self.get(&TopicId::Lead)? {
            ViewData::Lead(view) => Some(view),
            _ => None,
        }
    }

    pub fn weather(&self) -> Option<&WeatherView> {
        match self.get(&TopicId::Weather)? {
            ViewData::Weather(v) => Some(v),
            _ => None,
        }
    }

    pub fn containers(&self) -> Option<&ContainersView> {
        match self.get(&TopicId::Containers)? {
            ViewData::Containers(v) => Some(v),
            _ => None,
        }
    }

    pub fn panel(&self, worktree: &str) -> Option<&PanelView> {
        match self.get(&TopicId::Panel(worktree.to_owned()))? {
            ViewData::Panel(v) => Some(v),
            _ => None,
        }
    }

    pub fn topics(&self) -> impl Iterator<Item = &TopicId> {
        self.topics.keys()
    }

    pub fn len(&self) -> usize {
        self.topics.len()
    }

    pub fn is_empty(&self) -> bool {
        self.topics.is_empty()
    }

    /// Forget everything (a new connection starts from fresh snapshots).
    pub fn clear(&mut self) {
        self.topics.clear();
        self.malformed.clear();
        self.awaiting_snapshot.clear();
    }

    /// Fold one frame into the cache.
    pub fn apply(&mut self, frame: &EventFrame) -> ViewOutcome {
        match frame {
            EventFrame::ViewSnapshot {
                topic,
                epoch,
                incarnation,
                rev,
                schema,
                stale,
                stale_since_ms,
                body,
            } => self.set(
                TopicId::parse(topic),
                Stamp {
                    epoch: *epoch,
                    incarnation: *incarnation,
                    rev: *rev,
                    schema: *schema,
                    stale: *stale,
                    stale_since_ms: *stale_since_ms,
                },
                body,
            ),
            EventFrame::ViewDelta {
                topic,
                epoch,
                incarnation,
                base_rev,
                rev,
                body,
            } => {
                let topic = TopicId::parse(topic);
                if self.awaiting_snapshot.contains(&topic) {
                    return ViewOutcome::Ignored;
                }
                match self.topics.get(&topic).map(|held| held.stamp) {
                    // Another daemon instance or another life of the topic:
                    // what is held is not a base for this delta. Drop it and
                    // take the snapshot.
                    Some(held) if held.epoch != *epoch || held.incarnation != *incarnation => {
                        self.topics.remove(&topic);
                        self.malformed.remove(&topic);
                        self.awaiting_snapshot.insert(topic.clone());
                        ViewOutcome::NeedsResubscribe(topic)
                    }
                    Some(held)
                        if self.malformed.get(&topic)
                            == Some(&Stamp {
                                rev: *rev,
                                stale: false,
                                stale_since_ms: None,
                                ..held
                            }) =>
                    {
                        ViewOutcome::MalformedHeld(topic)
                    }
                    Some(held) if held.rev == *base_rev => {
                        let stamp = Stamp {
                            rev: *rev,
                            stale: false,
                            stale_since_ms: None,
                            ..held
                        };
                        self.set(topic, stamp, body)
                    }
                    // Already at or past this delta: a repeat or a late frame.
                    Some(held) if *rev <= held.rev => ViewOutcome::Ignored,
                    _ => {
                        self.awaiting_snapshot.insert(topic.clone());
                        ViewOutcome::NeedsResubscribe(topic)
                    }
                }
            }
            EventFrame::ViewGone { topic, .. } => {
                let topic = TopicId::parse(topic);
                self.awaiting_snapshot.remove(&topic);
                self.malformed.remove(&topic);
                match self.topics.remove(&topic) {
                    Some(_) => ViewOutcome::Removed(topic),
                    None => ViewOutcome::Ignored,
                }
            }
            _ => ViewOutcome::Ignored,
        }
    }

    /// Store `body` for `topic` under `stamp`, retaining a malformed marker
    /// when the body does not read.
    fn set(&mut self, topic: TopicId, stamp: Stamp, body: &str) -> ViewOutcome {
        match ViewData::parse(&topic, body.as_bytes()) {
            Some(data) => {
                self.malformed.remove(&topic);
                self.awaiting_snapshot.remove(&topic);
                self.topics.insert(topic.clone(), Entry { stamp, data });
                ViewOutcome::Updated(topic)
            }
            None => {
                self.awaiting_snapshot.remove(&topic);
                if self.malformed.get(&topic) == Some(&stamp) {
                    return ViewOutcome::MalformedHeld(topic);
                }
                self.malformed.insert(topic.clone(), stamp);
                self.topics.insert(
                    topic.clone(),
                    Entry {
                        stamp,
                        data: ViewData::Malformed,
                    },
                );
                ViewOutcome::Malformed(topic)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(topic: &str, rev: u64, body: &str) -> EventFrame {
        snap_in(topic, (1, 1), rev, body)
    }

    fn snap_in(topic: &str, (epoch, incarnation): (u64, u64), rev: u64, body: &str) -> EventFrame {
        EventFrame::ViewSnapshot {
            topic: topic.into(),
            epoch,
            incarnation,
            rev,
            schema: VIEW_SCHEMA,
            stale: false,
            stale_since_ms: None,
            body: body.into(),
        }
    }

    fn delta(topic: &str, base: u64, rev: u64, body: &str) -> EventFrame {
        delta_in(topic, (1, 1), base, rev, body)
    }

    fn delta_in(
        topic: &str,
        (epoch, incarnation): (u64, u64),
        base: u64,
        rev: u64,
        body: &str,
    ) -> EventFrame {
        EventFrame::ViewDelta {
            topic: topic.into(),
            epoch,
            incarnation,
            base_rev: base,
            rev,
            body: body.into(),
        }
    }

    fn gone(topic: &str) -> EventFrame {
        EventFrame::ViewGone {
            topic: topic.into(),
            epoch: 1,
            incarnation: 1,
        }
    }

    #[test]
    fn topics_round_trip_through_their_wire_form() {
        for topic in [
            TopicId::Sessions,
            TopicId::Worktrees,
            TopicId::Status,
            TopicId::Config,
            TopicId::Weather,
            TopicId::Metrics,
            TopicId::Usage,
            TopicId::Notifications,
            TopicId::Lead,
            TopicId::Calendar {
                year: 2026,
                month: 3,
            },
            TopicId::Sidebar,
            TopicId::Containers,
            TopicId::PanelSection {
                worktree: "wt_0123456789abcdef".into(),
                section: PanelSection::Ci,
            },
            TopicId::PanelSection {
                worktree: "wt_0123456789abcdef".into(),
                section: PanelSection::Review,
            },
            TopicId::Panel("/home/user/code/a b/ü".into()),
            TopicId::Panel("/w:with%odd chars".into()),
            TopicId::Unknown("pins".into()),
            TopicId::Unknown("panel:".into()),
        ] {
            assert_eq!(TopicId::parse(&topic.wire()), topic, "{topic}");
        }
    }

    #[test]
    fn panel_topics_percent_encode_the_path() {
        let topic = TopicId::Panel("/a/b c".into());
        assert_eq!(topic.wire(), "panel:%2Fa%2Fb%20c");
        assert_eq!(topic.worktree(), Some("/a/b c"));
        assert_eq!(TopicId::Sessions.worktree(), None);
        // Lowercase hex decodes too; the canonical form is uppercase.
        assert_eq!(TopicId::parse("panel:%2fa"), TopicId::Panel("/a".into()));
    }

    #[test]
    fn id_panel_sections_are_canonical_and_reject_malformed_ids() {
        let topic = TopicId::PanelSection {
            worktree: "wt_0123456789abcdef".into(),
            section: PanelSection::Pr,
        };
        assert_eq!(topic.wire(), "panel:wt_0123456789abcdef:pr");
        assert_eq!(TopicId::parse(&topic.wire()), topic);
        for raw in [
            "panel:wt_short:git",
            "panel:wt_0123456789abcdef:bad",
            "panel:wt_0123456789abcdef:git:extra",
        ] {
            assert!(matches!(TopicId::parse(raw), TopicId::Unknown(_)), "{raw}");
        }
    }

    #[test]
    fn calendar_topics_accept_only_canonical_real_month_names() {
        let topic = TopicId::Calendar {
            year: 2026,
            month: 3,
        };
        assert_eq!(topic.wire(), "calendar:2026-03");
        assert_eq!(TopicId::parse(&topic.wire()), topic);
        for raw in [
            "calendar:2026-3",
            "calendar:2026-03x",
            "calendar:2026/03",
            "calendar:0000-01",
            "calendar:2026-00",
            "calendar:2026-13",
        ] {
            assert_eq!(TopicId::parse(raw), TopicId::Unknown(raw.into()), "{raw}");
        }
    }

    #[test]
    fn review_and_notifications_bodies_parse_by_topic() {
        let review_topic = TopicId::PanelSection {
            worktree: "wt_0123456789abcdef".into(),
            section: PanelSection::Review,
        };
        let review = ViewData::parse(
            &review_topic,
            br#"{"base":"main","head_oid":"abc","threads":[{"id":"t1","resolved":true}]}"#,
        )
        .unwrap();
        let ViewData::PanelReview(review) = review else {
            panic!("review topic was not typed")
        };
        assert!(review.threads[0].resolved);
        let notifications = ViewData::parse(
            &TopicId::Notifications,
            br#"{"items":[{"id":7,"kind":"agent_done","title":"done"}],"unread":1}"#,
        )
        .unwrap();
        let ViewData::Notifications(notifications) = notifications else {
            panic!("notifications topic was not typed")
        };
        assert_eq!(notifications.items[0].id, 7);
        assert_eq!(notifications.unread, 1);
        let config = ViewData::parse(
            &TopicId::parse("config"),
            br#"{"keybinds":{"toggle-sidebar":"Ctrl Alt s"}}"#,
        )
        .unwrap();
        let ViewData::Config(config) = config else {
            panic!("config topic was not typed")
        };
        assert_eq!(config.keybinds["toggle-sidebar"], "Ctrl Alt s");
        // An older daemon sends no section and no generation.
        assert_eq!((config.generation, config.ui.version), (0, 0));
        assert_eq!(config.theme.palette(), None);
        let calendar = ViewData::parse(
            &TopicId::Calendar { year: 2026, month: 3 },
            br#"{"year":2026,"month":3,"grid_start":"2026-02-22","days":[{"date":"2026-02-22","events":[{"uid":"event","reminders":[{"minutes_before":5}]}]}],"clocks":[{"label":"local","zone":"UTC","is_home":true}]}"#,
        )
        .unwrap();
        let ViewData::Calendar(calendar) = calendar else {
            panic!("calendar topic was not typed")
        };
        assert_eq!(calendar.days[0].events[0]["uid"], "event");
        assert_eq!(
            calendar.days[0].events[0]["reminders"][0]["minutes_before"],
            5
        );
        assert_eq!(calendar.clocks[0].zone, "UTC");
    }

    #[test]
    fn config_theme_round_trips_and_tolerates_other_versions() {
        let mut palette = crate::theme::preset("nord").unwrap();
        crate::theme::extend_palette(&mut palette);
        palette.accent = "1;2;3".into();
        let mut view = ConfigView {
            theme: ConfigThemeView::from_palette("nord", &palette),
            ..Default::default()
        };
        let body = serde_json::to_vec(&view).unwrap();
        let back: ConfigView = serde_json::from_slice(&body).unwrap();
        assert_eq!(back.theme.palette(), Some(palette.clone()));

        // A missing, malformed or unknown token costs that token only.
        view.theme.tokens.remove("bg0");
        view.theme.tokens.insert("text".into(), "red".into());
        view.theme.tokens.insert("later".into(), "1;1;1".into());
        assert_eq!(view.theme.palette(), Some(palette));

        // A newer daemon's extra fields and section versions are not errors.
        let newer: ConfigView = serde_json::from_str(
            r#"{"keybinds":{"a":"b"},"theme":{"version":99,"x":1},"layout":{"version":1,"bars":[]},"new":{}}"#,
        )
        .unwrap();
        assert_eq!(newer.keybinds["a"], "b");
        assert_eq!(newer.theme.palette(), None);
    }

    #[test]
    fn pipeline_and_shares_topics_round_trip_and_parse_typed_bodies() {
        for (topic, body) in [
            (
                "pipeline",
                r#"{"rows":[{"id":4,"stage":"code","status":"running","issue":"THE-8","worktree":"wt","worktree_path":"/tmp/wt","agent":"coder","dispatched_at_ms":12}],"truncated":false}"#,
            ),
            (
                "shares",
                r#"{"items":[{"kind":"share","target":"3000","url":"https://share.invalid/x","expires_at_ms":null,"worktree":"/tmp/wt"}],"truncated":false}"#,
            ),
            (
                "lead",
                r#"{"configured":true,"state":"working","paused":false,"tab_sessions":1,"headless_running":false,"in_flight_until":null,"approvals":0,"first_request":null,"lanes":{"used":1,"limit":2},"automation_lanes":0,"spawns":{"used":1,"limit":24},"last":null,"last_at":null,"error":null,"token_ttl_secs":0,"truncated":false}"#,
            ),
            (
                "plugins",
                r#"{"published":true,"live":true,"rows":[{"plugin":"clock","in_flight":1}],"segments":[{"plugin":"clock","label":"Clock","text":"12:00"}],"truncated":false}"#,
            ),
        ] {
            let topic_id = TopicId::parse(topic);
            assert_eq!(topic_id.wire(), topic);
            assert!(ViewData::parse(&topic_id, body.as_bytes()).is_some());
        }
    }

    #[test]
    fn containers_topic_round_trips_and_parses_a_typed_body() {
        let topic = TopicId::parse("containers");
        assert_eq!(topic, TopicId::Containers);
        assert_eq!(topic.wire(), "containers");
        assert_eq!(topic.kind(), "containers");
        let body = br#"{"items":[{"name":"thegn-wt-1","image":"img:1","status":"Up 3 minutes","ours":true,"backend":"podman"}],"truncated":false}"#;
        let Some(ViewData::Containers(view)) = ViewData::parse(&topic, body) else {
            panic!("containers topic was not typed")
        };
        assert_eq!(view.items.len(), 1);
        assert!(view.items[0].ours);
        assert_eq!(view.items[0].backend, "podman");
        // A malformed parameter is not the containers topic.
        assert!(!TopicId::parse("containers:x").is_known());
    }

    #[test]
    fn worktree_ids_are_additive_on_old_wire_rows() {
        let row: WorktreeInfo = serde_json::from_str(
            r#"{"path":"/w","branch":"main","repo_root":"/r","created_at":1}"#,
        )
        .unwrap();
        assert!(row.id.is_empty());
    }

    #[test]
    fn path_aliases_collapse_to_one_panel_topic() {
        let one = TopicId::Panel("/home/u/wt".into());
        for raw in [
            "panel:%2Fhome%2Fu%2Fwt",
            "panel:%2Fhome%2Fu%2Fwt%2F",
            "panel:%2Fhome%2Fu%2F.%2Fwt",
            "panel:%2Fhome%2Fu%2F%2Fwt%2F.",
            "panel:%2fhome%2Fu%2Fwt",
        ] {
            assert_eq!(TopicId::parse(raw), one, "{raw}");
        }
        // Climbing is no topic at all.
        assert!(!TopicId::parse("panel:%2Fhome%2Fu%2F..%2Fx").is_known());
        assert!(!TopicId::parse("panel:%2Fa%00b").is_known());
        assert_eq!(TopicId::parse("panel:%2F"), TopicId::Panel("/".into()));
        // A hand-built topic is canonicalised the same way.
        assert_eq!(TopicId::Panel("/home/u/wt/".into()).canonical(), one);
        assert_eq!(TopicId::Sessions.canonical(), TopicId::Sessions);
        // Not absolute: left for the service to refuse.
        assert_eq!(TopicId::parse("panel:wt"), TopicId::Panel("wt".into()));
    }

    #[test]
    fn malformed_and_unknown_topics_are_unknown_not_errors() {
        for raw in ["", "nope", "panel:", "panel:%zz", "panel:%2", "panel:%FF"] {
            assert_eq!(TopicId::parse(raw), TopicId::Unknown(raw.into()), "{raw:?}");
        }
        let long = format!("panel:{}", "a".repeat(MAX_TOPIC_LEN));
        assert!(!TopicId::parse(&long).is_known());
        assert!(TopicId::Sessions.is_known());
        assert_eq!(TopicId::Unknown("pins:x".into()).kind(), "pins");
        assert_eq!(TopicId::Panel("/x".into()).kind(), "panel");
        assert_eq!(TopicId::Status.kind(), "status");
        assert_eq!(TopicId::Weather.kind(), "weather");
        assert_eq!(TopicId::Worktrees.kind(), "worktrees");
    }

    #[test]
    fn topics_serialize_as_strings() {
        let json = serde_json::to_string(&TopicId::Panel("/w".into())).unwrap();
        assert_eq!(json, r#""panel:%2Fw""#);
        let back: TopicId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, TopicId::Panel("/w".into()));
        let unknown: TopicId = serde_json::from_str(r#""bars""#).unwrap();
        assert_eq!(unknown, TopicId::Unknown("bars".into()));
        assert_eq!(TopicId::Sessions.to_string(), "sessions");
    }

    #[test]
    fn commands_use_a_lowercase_type_tag() {
        let json = r#"{"type":"subscribe","topics":["sessions","panel:%2Fw","bars"]}"#;
        let cmd: ViewCommand = serde_json::from_str(json).unwrap();
        assert_eq!(
            cmd,
            ViewCommand::Subscribe {
                topics: vec![
                    TopicId::Sessions,
                    TopicId::Panel("/w".into()),
                    TopicId::Unknown("bars".into())
                ]
            }
        );
        assert_eq!(serde_json::to_string(&cmd).unwrap(), json);
        let un: ViewCommand =
            serde_json::from_str(r#"{"type":"unsubscribe","topics":[]}"#).unwrap();
        assert_eq!(un, ViewCommand::Unsubscribe { topics: vec![] });
        assert!(serde_json::from_str::<ViewCommand>(r#"{"type":"nope"}"#).is_err());
    }

    #[test]
    fn bodies_default_every_field_and_ignore_unknown_ones() {
        let s: SessionsView = serde_json::from_str("{}").unwrap();
        assert_eq!(s, SessionsView::default());
        let p: PanelView = serde_json::from_str(
            r#"{"worktree":"/w","future":{"x":1},"git":{"state":"not_configured"}}"#,
        )
        .unwrap();
        assert_eq!(p.worktree, "/w");
        assert_eq!(p.git, Section::NotConfigured);
        assert_eq!(p.pr, Section::NotConfigured);
        let st: StatusView = serde_json::from_str(r#"{"session_count":3}"#).unwrap();
        assert_eq!(st.session_count, 3);
        assert!(st.maintenance.is_empty());
        let w: WorktreesView = serde_json::from_str(r#"{"worktrees":[]}"#).unwrap();
        assert!(w.worktrees.is_empty());
    }

    #[test]
    fn sidebar_and_status_projection_fixtures_round_trip_every_field() {
        // Keep this fixture explicit: adding a projected field to either DTO
        // must update the wire contract fixture instead of silently relying
        // on `Default` or a partial sample.
        let sidebar_json = r#"{
            "workspaces":[{"repo_root":"/repos/app","name":"Application","kind":"repo"}],
            "worktrees":[{
                "id":"wt-1",
                "path":"/repos/app/worktrees/fix",
                "workspace":0,
                "workspace_slug":"app",
                "workspace_name":"Application",
                "workspace_kind":"repo",
                "tab_name":"app/fix/sidebar",
                "repo_root":"/repos/app",
                "branch":"fix/sidebar",
                "location":"ssh://builder/app",
                "env_name":"dev",
                "sandbox_backend":"container",
                "sandbox_profile":"strict",
                "env_degraded":true,
                "external":true,
                "dirty":2,
                "ahead":3,
                "behind":4,
                "pr":{"number":42,"state":"open"},
                "ci":"running",
                "tier":"active",
                "pinned":true,
                "folder":"In progress"
            }],
            "folders":[{
                "repo_root":"/repos/app",
                "name":"In progress",
                "folder_id":9,
                "position":2
            }],
            "templates":["rust"],
            "truncated":true
        }"#;
        let status_json = r#"{
            "daemon_version":"1.2.3",
            "daemon_id":"daemon-a",
            "session_count":5,
            "accepting":true,
            "proto":7,
            "features":["views.v1","sidebar.v1"],
            "maintenance":[{"name":"vps_reaper","last_run_ms":1000,"next_run_ms":301000,"in_flight":true}],
            "truncated":true
        }"#;

        let sidebar: SidebarView = serde_json::from_str(sidebar_json).unwrap();
        assert_eq!(
            sidebar,
            SidebarView {
                workspaces: vec![SidebarWorkspaceView {
                    repo_root: "/repos/app".into(),
                    name: "Application".into(),
                    kind: "repo".into(),
                }],
                worktrees: vec![SidebarWorktreeView {
                    id: "wt-1".into(),
                    path: "/repos/app/worktrees/fix".into(),
                    workspace: Some(0),
                    workspace_slug: "app".into(),
                    workspace_name: "Application".into(),
                    workspace_kind: "repo".into(),
                    tab_name: "app/fix/sidebar".into(),
                    repo_root: "/repos/app".into(),
                    branch: "fix/sidebar".into(),
                    location: "ssh://builder/app".into(),
                    env_name: Some("dev".into()),
                    sandbox_backend: Some("container".into()),
                    sandbox_profile: Some("strict".into()),
                    env_degraded: true,
                    external: true,
                    dirty: 2,
                    ahead: 3,
                    behind: 4,
                    git_pending: false,
                    pr: Some(SidebarPrView {
                        number: 42,
                        state: "open".into(),
                    }),
                    ci: Some("running".into()),
                    tier: Some("active".into()),
                    pinned: Some(true),
                    folder: Some("In progress".into()),
                }],
                folders: vec![SidebarFolderView {
                    repo_root: "/repos/app".into(),
                    name: "In progress".into(),
                    folder_id: 9,
                    position: 2,
                }],
                templates: vec!["rust".into()],
                truncated: true,
            }
        );
        assert_eq!(
            serde_json::to_value(&sidebar).unwrap(),
            serde_json::from_str::<serde_json::Value>(sidebar_json).unwrap()
        );
        let status: StatusView = serde_json::from_str(status_json).unwrap();
        assert_eq!(
            status,
            StatusView {
                daemon_version: "1.2.3".into(),
                daemon_id: "daemon-a".into(),
                session_count: 5,
                accepting: true,
                proto: 7,
                features: vec!["views.v1".into(), "sidebar.v1".into()],
                maintenance: vec![MaintenancePassView {
                    name: "vps_reaper".into(),
                    last_run_ms: 1000,
                    next_run_ms: 301_000,
                    in_flight: true,
                }],
                truncated: true,
            }
        );
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::from_str::<serde_json::Value>(status_json).unwrap()
        );
    }

    #[test]
    fn sidebar_and_status_fixtures_ignore_unknown_and_absent_optional_fields() {
        let sidebar: SidebarView = serde_json::from_str(
            r#"{
                "worktrees":[{
                    "id":"wt-1",
                    "path":"/repos/app/worktrees/fix",
                    "future_badge":{"text":"new"},
                    "pr":{"number":42,"state":"open","draft":true}
                }],
                "folders":[{"repo_root":"/repos/app","name":"Later","folder_id":3,"position":1,"color":"blue"}],
                "templates":[],
                "future_sidebar_field":true
            }"#,
        )
        .unwrap();
        let worktree = &sidebar.worktrees[0];
        assert_eq!(worktree.pr.as_ref().map(|pr| pr.number), Some(42));
        assert_eq!(worktree.env_name, None);
        assert_eq!(worktree.sandbox_backend, None);
        assert_eq!(worktree.sandbox_profile, None);
        assert_eq!(worktree.ci, None);
        assert_eq!(worktree.tier, None);
        assert_eq!(worktree.pinned, None);
        assert_eq!(worktree.folder, None);

        let status: StatusView = serde_json::from_str(
            r#"{"daemon_id":"daemon-a","future_status_field":{"mode":"new"}}"#,
        )
        .unwrap();
        assert_eq!(status.daemon_id, "daemon-a");
        assert_eq!(
            status,
            StatusView {
                daemon_id: "daemon-a".into(),
                ..StatusView::default()
            }
        );
    }

    #[test]
    fn status_accepting_false_round_trips_as_an_explicit_boolean() {
        let status = StatusView {
            accepting: false,
            truncated: true,
            ..StatusView::default()
        };

        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["accepting"], false);
        assert_eq!(value["truncated"], true);

        let decoded: StatusView = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, status);
    }

    #[test]
    fn sections_encode_state_and_tolerate_future_states() {
        let ready: Section<GitStatusView> = Section::Ready(GitStatusView {
            files: vec![GitFileView {
                path: "a".into(),
                code: "M ".into(),
                ..Default::default()
            }],
            truncated: false,
            index_tree: None,
        });
        let json = serde_json::to_string(&ready).unwrap();
        assert!(json.starts_with(r#"{"state":"ready","value":"#), "{json}");
        assert_eq!(
            serde_json::from_str::<Section<GitStatusView>>(&json).unwrap(),
            ready
        );
        let un: Section<PrView> = Section::Unavailable {
            detail: "forge down".into(),
        };
        let json = serde_json::to_string(&un).unwrap();
        assert_eq!(serde_json::from_str::<Section<PrView>>(&json).unwrap(), un);
        let future: Section<PrView> =
            serde_json::from_str(r#"{"state":"rate_limited","retry":5}"#).unwrap();
        assert_eq!(future, Section::Unknown);
        assert!(ready.ready().is_some());
        assert!(un.ready().is_none());
    }

    #[test]
    fn an_unknown_section_state_decodes_as_unknown_whatever_it_carries() {
        // The derived decoder failed here ("invalid type: map, expected unit
        // variant"), which made the whole body malformed.
        for json in [
            r#"{"state":"rate_limited","value":{"retry":5}}"#,
            r#"{"state":"rate_limited","value":"soon"}"#,
            r#"{"state":"rate_limited","value":null}"#,
            r#"{"state":"rate_limited","value":[1,2],"extra":true}"#,
            r#"{"state":""}"#,
        ] {
            let section: Section<PrView> = serde_json::from_str(json).unwrap();
            assert_eq!(section, Section::Unknown, "{json}");
        }
        // Inside a whole body, one unknown section degrades alone.
        let panel: PanelView = serde_json::from_str(
            r#"{"worktree":"/w","git":{"state":"quantum","value":{"x":1}},"pr":{"state":"ready","value":{"number":3}}}"#,
        )
        .unwrap();
        assert_eq!(panel.git, Section::Unknown);
        assert_eq!(panel.pr.ready().map(|pr| pr.number), Some(3));
        // The known states still need what they need.
        assert!(serde_json::from_str::<Section<PrView>>(r#"{"state":"ready"}"#).is_err());
        assert!(serde_json::from_str::<Section<PrView>>(r#"{"value":{}}"#).is_err());
        assert_eq!(
            serde_json::from_str::<Section<PrView>>(r#"{"state":"unavailable"}"#).unwrap(),
            Section::Unavailable {
                detail: String::new()
            }
        );
    }

    #[test]
    fn unavailable_detail_is_cut_at_a_character_boundary() {
        assert_eq!(
            Section::<PrView>::unavailable("short"),
            Section::Unavailable {
                detail: "short".into()
            }
        );
        // A multi-byte character straddling the limit is dropped whole.
        let long = "é".repeat(MAX_SECTION_DETAIL);
        let Section::Unavailable { detail } = Section::<PrView>::unavailable(long) else {
            panic!("unavailable");
        };
        assert!(detail.len() <= MAX_SECTION_DETAIL + '…'.len_utf8());
        assert!(detail.ends_with('…'));
        assert!(detail.starts_with("éé"));
    }

    #[test]
    fn ci_states_tolerate_unknown_variants() {
        let run: CiRunView =
            serde_json::from_str(r#"{"id":"1","state":"queued_remotely"}"#).unwrap();
        assert_eq!(run.state, CiRunState::Unknown);
        let run: CiRunView = serde_json::from_str(r#"{"id":"1","state":"pass"}"#).unwrap();
        assert_eq!(run.state, CiRunState::Pass);
    }

    #[test]
    fn small_bodies_pass_through_encode_fitting_untouched() {
        let view = SessionsView {
            sessions: vec![SessionInfo {
                id: "s1".into(),
                ..SessionInfo::default()
            }],
            truncated: false,
        };
        let bytes = encode_fitting(view.clone());
        assert_eq!(
            serde_json::from_slice::<SessionsView>(&bytes).unwrap(),
            view
        );
    }

    fn big_session(i: usize) -> SessionInfo {
        SessionInfo {
            id: format!("s{i}"),
            program: "p".repeat(1024),
            ..SessionInfo::default()
        }
    }

    #[test]
    fn oversize_bodies_are_cut_and_flagged_not_sent_whole() {
        let view = SessionsView {
            sessions: (0..3000).map(big_session).collect(),
            truncated: false,
        };
        let bytes = encode_fitting(view);
        assert!(bytes.len() <= MAX_VIEW_BODY, "{}", bytes.len());
        let back: SessionsView = serde_json::from_slice(&bytes).unwrap();
        assert!(back.truncated);
        assert!(!back.sessions.is_empty() && back.sessions.len() < 3000);
    }

    #[test]
    fn oversize_worktrees_panels_and_status_fit_too() {
        let worktrees = WorktreesView {
            worktrees: (0..20_000)
                .map(|i| WorktreeInfo {
                    id: format!("wt_{i:016x}"),
                    path: format!("/w/{i}/{}", "x".repeat(100)),
                    branch: "b".into(),
                    repo_root: "/r".into(),
                    location: String::new(),
                    created_at: 0,
                })
                .collect(),
            truncated: false,
        };
        let bytes = encode_fitting(worktrees);
        assert!(bytes.len() <= MAX_VIEW_BODY);
        assert!(
            serde_json::from_slice::<WorktreesView>(&bytes)
                .unwrap()
                .truncated
        );

        let panel = PanelView {
            worktree: "/w".into(),
            git: Section::Ready(GitStatusView {
                files: (0..40_000)
                    .map(|i| GitFileView {
                        path: format!("dir/{i}/{}", "f".repeat(60)),
                        code: "??".into(),
                        ..Default::default()
                    })
                    .collect(),
                truncated: false,
                index_tree: None,
            }),
            ci: Section::Ready(CiView {
                runs: (0..5000)
                    .map(|i| CiRunView {
                        id: i.to_string(),
                        title: "t".repeat(300),
                        ..CiRunView::default()
                    })
                    .collect(),
                ..CiView::default()
            }),
            ..PanelView::default()
        };
        let bytes = encode_fitting(panel);
        assert!(bytes.len() <= MAX_VIEW_BODY);
        let back: PanelView = serde_json::from_slice(&bytes).unwrap();
        assert!(back.truncated);
        assert!(back.git.ready().unwrap().truncated);
        assert!(back.ci.ready().unwrap().truncated);

        let status = StatusView {
            features: (0..200_000)
                .map(|i| format!("feature-{i}-{}", "y".repeat(10)))
                .collect(),
            ..StatusView::default()
        };
        let bytes = encode_fitting(status);
        assert!(bytes.len() <= MAX_VIEW_BODY);
        assert!(
            serde_json::from_slice::<StatusView>(&bytes)
                .unwrap()
                .truncated
        );
    }

    /// The owner-scale fleet: 2500 worktrees spread over 10 repos.
    const FLEET_ROWS: usize = 2500;

    fn fleet_repo_root(i: usize) -> String {
        format!("/home/user/code/organisation/repo-{:02}", i % 10)
    }

    fn fleet_branch(i: usize) -> String {
        format!("tg/feature-name-{i}")
    }

    /// About 80 characters, like a managed worktree path.
    fn fleet_path(i: usize) -> String {
        format!(
            "/home/user/code/.thegn/worktrees/repo-{:02}/tg-feature-name-{i}--{i:016x}",
            i % 10
        )
    }

    /// Shaped like the daemon's rows: labels live in the workspace table, and
    /// every launched worktree has an observed backend, plain `host` included.
    fn fleet_sidebar_row(i: usize) -> SidebarWorktreeView {
        SidebarWorktreeView {
            id: format!("wt_{i:016x}"),
            path: fleet_path(i),
            workspace: Some((i % 10) as u32),
            workspace_slug: format!("repo-{:02}", i % 10),
            tab_name: format!("repo-{:02}/{}", i % 10, fleet_branch(i)),
            repo_root: fleet_repo_root(i),
            branch: fleet_branch(i),
            sandbox_backend: Some("host".into()),
            dirty: 3,
            ahead: 2,
            behind: 1,
            pr: Some(SidebarPrView {
                number: 4000 + i as u64,
                state: "open".into(),
            }),
            ci: Some("pass".into()),
            ..SidebarWorktreeView::default()
        }
    }

    /// Prints the cost of a body before fitting, so the number is the real
    /// bytes per row even when [`encode_fitting`] goes on to cut rows.
    #[allow(clippy::disallowed_macros, reason = "test measurement output")]
    fn print_fleet_cost<T: Serialize>(name: &str, view: &T) {
        let full = serde_json::to_vec(view).unwrap().len();
        eprintln!(
            "{name} view: {full} bytes unfitted, {} bytes/row at N={FLEET_ROWS}, limit {MAX_VIEW_BODY}",
            full / FLEET_ROWS
        );
    }

    #[test]
    fn worktrees_view_fits_an_owner_scale_fleet() {
        let view = WorktreesView {
            worktrees: (0..FLEET_ROWS)
                .map(|i| WorktreeInfo {
                    id: format!("wt_{i:016x}"),
                    path: fleet_path(i),
                    branch: fleet_branch(i),
                    repo_root: fleet_repo_root(i),
                    location: String::new(),
                    created_at: 1_766_000_000 + i as i64,
                })
                .collect(),
            truncated: false,
        };
        print_fleet_cost("worktrees", &view);
        let back: WorktreesView = serde_json::from_slice(&encode_fitting(view)).unwrap();
        assert!(
            !back.truncated,
            "worktrees body truncated at N={FLEET_ROWS}: kept {} rows",
            back.worktrees.len()
        );
        assert_eq!(back.worktrees.len(), FLEET_ROWS);
    }

    #[test]
    fn sidebar_view_fits_an_owner_scale_fleet() {
        let view = SidebarView {
            workspaces: (0..10)
                .map(|i| SidebarWorkspaceView {
                    repo_root: fleet_repo_root(i),
                    name: format!("Repo {i:02}"),
                    kind: "repo".into(),
                })
                .collect(),
            worktrees: (0..FLEET_ROWS).map(fleet_sidebar_row).collect(),
            ..SidebarView::default()
        };
        print_fleet_cost("sidebar", &view);
        let back: SidebarView = serde_json::from_slice(&encode_fitting(view)).unwrap();
        assert!(
            !back.truncated,
            "sidebar body truncated at N={FLEET_ROWS}: kept {} rows",
            back.worktrees.len()
        );
        assert_eq!(back.worktrees.len(), FLEET_ROWS);
    }

    /// A body whose size no row-dropping can fix still yields a frame-sized,
    /// valid body.
    #[test]
    fn a_body_with_nothing_left_to_cut_becomes_the_truncated_marker() {
        let view = SessionsView {
            sessions: vec![SessionInfo {
                id: "x".repeat(MAX_VIEW_BODY + 10),
                ..SessionInfo::default()
            }],
            truncated: false,
        };
        // One row cannot be halved below one row, so it is dropped entirely and
        // the empty, flagged body is what is left.
        let bytes = encode_fitting(view);
        let back: SessionsView = serde_json::from_slice(&bytes).unwrap();
        assert!(back.truncated);
        assert!(back.sessions.is_empty());

        let status = StatusView {
            daemon_version: "v".repeat(MAX_VIEW_BODY + 1),
            ..StatusView::default()
        };
        let bytes = encode_fitting(status);
        assert_eq!(bytes, TRUNCATED_BODY.as_bytes());
    }

    /// The fallback is an explicit state, never a valid empty body: a client
    /// must not draw a cut panel as "nothing here".
    #[test]
    fn the_truncated_marker_reads_as_truncated_for_every_topic() {
        for topic in [
            TopicId::Sessions,
            TopicId::Worktrees,
            TopicId::Status,
            TopicId::Panel("/w".into()),
            TopicId::Unknown("bars".into()),
        ] {
            assert_eq!(
                ViewData::parse(&topic, TRUNCATED_BODY.as_bytes()),
                Some(ViewData::Truncated),
                "{topic}"
            );
        }
        let mut cache = ViewCache::new();
        assert_eq!(
            cache.apply(&snap("panel:%2Fw", 1, TRUNCATED_BODY)),
            ViewOutcome::Updated(TopicId::Panel("/w".into()))
        );
        assert!(cache.panel("/w").is_none(), "not an empty panel");
        assert_eq!(
            cache.get(&TopicId::Panel("/w".into())),
            Some(&ViewData::Truncated)
        );
    }

    #[test]
    fn view_data_parses_by_topic() {
        let sessions = ViewData::parse(&TopicId::Sessions, br#"{"sessions":[]}"#);
        assert!(matches!(sessions, Some(ViewData::Sessions(_))));
        assert!(matches!(
            ViewData::parse(&TopicId::Worktrees, b"{}"),
            Some(ViewData::Worktrees(_))
        ));
        assert!(matches!(
            ViewData::parse(&TopicId::Panel("/w".into()), b"{}"),
            Some(ViewData::Panel(_))
        ));
        assert!(matches!(
            ViewData::parse(&TopicId::Status, b"{}"),
            Some(ViewData::Status(_))
        ));
        assert!(matches!(
            ViewData::parse(&TopicId::Unknown("bars".into()), br#"{"a":1}"#),
            Some(ViewData::Unknown(_))
        ));
        assert!(ViewData::parse(&TopicId::Sessions, b"not json").is_none());
        assert!(ViewData::parse(&TopicId::Sessions, b"[1]").is_none());
    }

    #[test]
    fn sidebar_rows_leave_default_fields_off_the_wire() {
        let row = SidebarWorktreeView {
            id: "wt_1".into(),
            path: "/r/w".into(),
            workspace_slug: "r".into(),
            tab_name: "r/w".into(),
            repo_root: "/r".into(),
            ..SidebarWorktreeView::default()
        };
        let wire = serde_json::to_value(&row).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "id": "wt_1",
                "path": "/r/w",
                "workspace_slug": "r",
                "tab_name": "r/w",
                "repo_root": "/r",
            })
        );
        assert_eq!(
            serde_json::from_value::<SidebarWorktreeView>(wire).unwrap(),
            row
        );
    }

    #[test]
    fn sidebar_workspace_labels_read_from_the_table_or_an_older_row() {
        let older: SidebarView = serde_json::from_str(
            r#"{"worktrees":[{"id":"wt_1","path":"/r/w","workspace_slug":"app",
                "workspace_name":"Application","workspace_kind":"repo","repo_root":"/r",
                "position":3,"created_at":1700000000,
                "location":"","env_name":null,"env_degraded":false,"dirty":0,"pr":null}],
                "folders":[],"templates":[],"truncated":false}"#,
        )
        .unwrap();
        assert_eq!(
            older.workspace_of(&older.worktrees[0]),
            ("Application", "repo")
        );

        let current: SidebarView = serde_json::from_str(
            r#"{"workspaces":[{"repo_root":"/a","name":"A","kind":"repo"},
                {"repo_root":"/b","name":"B","kind":"dir"}],
                "worktrees":[{"id":"wt_1","workspace":1},{"id":"wt_2","workspace":9}]}"#,
        )
        .unwrap();
        assert_eq!(current.workspace_of(&current.worktrees[0]), ("B", "dir"));
        assert_eq!(
            current.workspace_of(&current.worktrees[1]),
            ("", ""),
            "an index past the table is not a panic"
        );
    }

    #[test]
    fn sidebar_rows_decode_additive_fields_and_shrink_as_truncated() {
        let older: SidebarView = serde_json::from_str(
            r#"{"worktrees":[{"id":"wt_1","path":"/r/w","dirty":1}],"folders":[],"templates":[]}"#,
        )
        .unwrap();
        assert_eq!(older.worktrees[0].branch, "");
        assert!(!older.truncated);

        let mut view = SidebarView {
            worktrees: vec![SidebarWorktreeView::default(); 4],
            ..SidebarView::default()
        };
        assert!(view.shrink());
        view.mark_truncated();
        assert_eq!(view.worktrees.len(), 2);
        assert!(view.truncated);
        assert!(!SidebarView::default().shrink());
    }

    #[test]
    fn a_snapshot_replaces_and_a_matching_delta_advances() {
        let mut cache = ViewCache::new();
        assert!(cache.is_empty());
        assert_eq!(
            cache.apply(&snap("status", 1, r#"{"session_count":1}"#)),
            ViewOutcome::Updated(TopicId::Status)
        );
        assert_eq!(cache.rev(&TopicId::Status), Some(1));
        assert_eq!(cache.schema(&TopicId::Status), Some(VIEW_SCHEMA));
        assert_eq!(cache.status().unwrap().session_count, 1);
        assert_eq!(
            cache.apply(&delta("status", 1, 2, r#"{"session_count":2}"#)),
            ViewOutcome::Updated(TopicId::Status)
        );
        assert_eq!(cache.rev(&TopicId::Status), Some(2));
        assert_eq!(cache.status().unwrap().session_count, 2);
        // A snapshot is unconditional, even one behind the held revision.
        cache.apply(&snap("status", 1, r#"{"session_count":9}"#));
        assert_eq!(cache.rev(&TopicId::Status), Some(1));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.topics().count(), 1);
    }

    #[test]
    fn a_base_rev_mismatch_asks_for_a_resubscribe_once() {
        let mut cache = ViewCache::new();
        cache.apply(&snap("sessions", 4, "{}"));
        // rev 5 was lost; the delta at 6 is based on 5.
        assert_eq!(
            cache.apply(&delta("sessions", 5, 6, "{}")),
            ViewOutcome::NeedsResubscribe(TopicId::Sessions)
        );
        // The cache keeps drawing the last good state meanwhile...
        assert_eq!(cache.rev(&TopicId::Sessions), Some(4));
        // ...and ignores further deltas until the snapshot arrives.
        assert_eq!(
            cache.apply(&delta("sessions", 6, 7, "{}")),
            ViewOutcome::Ignored
        );
        assert_eq!(
            cache.apply(&snap("sessions", 7, "{}")),
            ViewOutcome::Updated(TopicId::Sessions)
        );
        assert_eq!(
            cache.apply(&delta("sessions", 7, 8, "{}")),
            ViewOutcome::Updated(TopicId::Sessions)
        );
    }

    #[test]
    fn a_delta_without_a_snapshot_needs_a_resubscribe_and_old_deltas_are_ignored() {
        let mut cache = ViewCache::new();
        assert_eq!(
            cache.apply(&delta("worktrees", 1, 2, "{}")),
            ViewOutcome::NeedsResubscribe(TopicId::Worktrees)
        );
        let mut cache = ViewCache::new();
        cache.apply(&snap("worktrees", 5, "{}"));
        assert_eq!(
            cache.apply(&delta("worktrees", 3, 4, "{}")),
            ViewOutcome::Ignored
        );
        assert_eq!(
            cache.apply(&delta("worktrees", 3, 5, "{}")),
            ViewOutcome::Ignored
        );
        assert_eq!(cache.rev(&TopicId::Worktrees), Some(5));
    }

    #[test]
    fn gone_removes_the_topic_and_a_second_gone_is_ignored() {
        let mut cache = ViewCache::new();
        cache.apply(&snap("panel:%2Fw", 1, r#"{"worktree":"/w"}"#));
        assert_eq!(cache.panel("/w").unwrap().worktree, "/w");
        let gone = gone("panel:%2Fw");
        assert_eq!(
            cache.apply(&gone),
            ViewOutcome::Removed(TopicId::Panel("/w".into()))
        );
        assert!(cache.panel("/w").is_none());
        assert_eq!(cache.apply(&gone), ViewOutcome::Ignored);
    }

    #[test]
    fn a_gone_topic_can_be_resubscribed_after_a_broken_chain() {
        let mut cache = ViewCache::new();
        cache.apply(&snap("status", 1, "{}"));
        cache.apply(&delta("status", 9, 10, "{}"));
        cache.apply(&gone("status"));
        assert_eq!(
            cache.apply(&snap("status", 1, "{}")),
            ViewOutcome::Updated(TopicId::Status)
        );
    }

    #[test]
    fn malformed_bodies_are_held_and_a_repeat_is_not_requested_again() {
        let mut cache = ViewCache::new();
        cache.apply(&snap("status", 1, r#"{"session_count":1}"#));
        assert_eq!(
            cache.apply(&delta("status", 1, 2, "not json")),
            ViewOutcome::Malformed(TopicId::Status)
        );
        assert!(matches!(
            cache.get(&TopicId::Status),
            Some(ViewData::Malformed)
        ));
        assert_eq!(
            cache.apply(&delta("status", 1, 2, "not json")),
            ViewOutcome::MalformedHeld(TopicId::Status)
        );
        assert_eq!(cache.rev(&TopicId::Status), Some(2));
    }

    #[test]
    fn a_new_malformed_stamp_is_reported_once_and_valid_data_clears_it() {
        let mut cache = ViewCache::new();
        assert_eq!(
            cache.apply(&snap("status", 1, "not json")),
            ViewOutcome::Malformed(TopicId::Status)
        );
        assert_eq!(
            cache.apply(&snap("status", 1, "not json")),
            ViewOutcome::MalformedHeld(TopicId::Status)
        );
        assert_eq!(
            cache.apply(&snap("status", 2, "still not json")),
            ViewOutcome::Malformed(TopicId::Status)
        );
        assert_eq!(
            cache.apply(&snap("status", 2, r#"{"session_count":3}"#)),
            ViewOutcome::Updated(TopicId::Status)
        );
        assert_eq!(cache.status().unwrap().session_count, 3);
    }

    #[test]
    fn a_new_daemon_stamp_can_report_the_same_bad_revision_again() {
        let mut cache = ViewCache::new();
        assert_eq!(
            cache.apply(&snap_in("status", (1, 1), 7, "not json")),
            ViewOutcome::Malformed(TopicId::Status)
        );
        assert_eq!(
            cache.apply(&snap_in("status", (1, 1), 7, "not json")),
            ViewOutcome::MalformedHeld(TopicId::Status)
        );
        assert_eq!(
            cache.apply(&snap_in("status", (2, 1), 7, "not json")),
            ViewOutcome::Malformed(TopicId::Status)
        );
    }

    #[test]
    fn a_change_of_epoch_or_incarnation_drops_the_held_body() {
        let mut cache = ViewCache::new();
        cache.apply(&snap_in("status", (5, 2), 7, r#"{"session_count":1}"#));
        assert_eq!(cache.epoch(&TopicId::Status), Some(5));
        assert_eq!(cache.incarnation(&TopicId::Status), Some(2));
        // The same revision chain from another daemon instance is not a base.
        assert_eq!(
            cache.apply(&delta_in("status", (6, 2), 7, 8, "{}")),
            ViewOutcome::NeedsResubscribe(TopicId::Status)
        );
        assert!(cache.status().is_none(), "the old instance's body is gone");
        // ... and deltas wait for the snapshot, which takes the new identity.
        assert_eq!(
            cache.apply(&delta_in("status", (6, 2), 8, 9, "{}")),
            ViewOutcome::Ignored
        );
        assert_eq!(
            cache.apply(&snap_in("status", (6, 1), 1, r#"{"session_count":4}"#)),
            ViewOutcome::Updated(TopicId::Status)
        );
        assert_eq!(cache.status().unwrap().session_count, 4);
        // A new incarnation of the topic (revisions restarted) likewise.
        assert_eq!(
            cache.apply(&delta_in("status", (6, 2), 1, 2, "{}")),
            ViewOutcome::NeedsResubscribe(TopicId::Status)
        );
        // A snapshot of another identity replaces unconditionally, even at a
        // lower revision.
        cache.apply(&snap_in("status", (6, 3), 1, r#"{"session_count":9}"#));
        assert_eq!(cache.rev(&TopicId::Status), Some(1));
        assert_eq!(cache.status().unwrap().session_count, 9);
    }

    #[test]
    fn stale_snapshots_are_marked_until_a_live_delta_confirms_them() {
        let mut cache = ViewCache::new();
        let stale = EventFrame::ViewSnapshot {
            topic: "sessions".into(),
            epoch: 1,
            incarnation: 1,
            rev: 0,
            schema: VIEW_SCHEMA,
            stale: true,
            stale_since_ms: None,
            body: r#"{"sessions":[]}"#.into(),
        };
        cache.apply(&stale);
        assert_eq!(cache.is_stale(&TopicId::Sessions), Some(true));
        cache.apply(&delta("sessions", 0, 1, r#"{"sessions":[]}"#));
        assert_eq!(cache.is_stale(&TopicId::Sessions), Some(false));
        assert_eq!(cache.is_stale(&TopicId::Status), None);

        // A reconnect marks what is held stale; the next snapshot clears it.
        cache.mark_stale();
        assert_eq!(cache.is_stale(&TopicId::Sessions), Some(true));
        assert!(cache.sessions().is_some(), "still drawn meanwhile");
        cache.apply(&snap("sessions", 3, r#"{"sessions":[]}"#));
        assert_eq!(cache.is_stale(&TopicId::Sessions), Some(false));
    }

    #[test]
    fn refresh_commands_use_a_lowercase_type_tag() {
        let json = r#"{"type":"refresh","topics":["usage"]}"#;
        let cmd: ViewCommand = serde_json::from_str(json).unwrap();
        assert_eq!(
            cmd,
            ViewCommand::Refresh {
                topics: vec![TopicId::Usage]
            }
        );
        assert_eq!(serde_json::to_string(&cmd).unwrap(), json);
    }

    #[test]
    fn view_replies_default_their_identity_fields() {
        let reply: ViewReply = serde_json::from_str(r#"{"topic":"status"}"#).unwrap();
        assert_eq!((reply.epoch, reply.incarnation, reply.rev), (0, 0, 0));
    }

    #[test]
    fn non_view_frames_and_unknown_topics_are_handled() {
        let mut cache = ViewCache::new();
        assert_eq!(cache.apply(&EventFrame::Sessions), ViewOutcome::Ignored);
        assert_eq!(
            cache.apply(&snap("bars", 1, r#"{"x":1}"#)),
            ViewOutcome::Updated(TopicId::Unknown("bars".into()))
        );
        assert!(matches!(
            cache.get(&TopicId::Unknown("bars".into())),
            Some(ViewData::Unknown(_))
        ));
        assert!(cache.sessions().is_none());
        assert!(cache.worktrees().is_none());
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn typed_accessors_return_the_matching_view_only() {
        let mut cache = ViewCache::new();
        cache.apply(&snap("sessions", 1, r#"{"sessions":[]}"#));
        cache.apply(&snap("worktrees", 1, r#"{"worktrees":[]}"#));
        assert!(cache.sessions().is_some());
        assert!(cache.worktrees().is_some());
        assert!(cache.status().is_none());
        assert!(cache.panel("/nope").is_none());
    }

    #[test]
    fn weather_bodies_default_tolerate_the_future_and_cut_forecast_rows() {
        let empty: WeatherView = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.reading, None);
        // A newer daemon's sky class and extra fields still decode.
        let body = r#"{"reading":{"provider":"x","sky":"hail","new":1,"forecast":[{"date":"2026-01-02","sky":"rain"}]},"extra":true}"#;
        let view: WeatherView = serde_json::from_str(body).unwrap();
        let reading = view.reading.expect("a reading");
        assert_eq!(reading.sky, SkyView::Unknown);
        assert_eq!(reading.forecast[0].sky, SkyView::Rain);
        assert_eq!(TopicId::parse("weather"), TopicId::Weather);
        assert_eq!(TopicId::Weather.wire(), "weather");
        assert!(TopicId::Weather.is_known());

        let mut big = WeatherView {
            reading: Some(WeatherReading {
                forecast: vec![ForecastDayView::default(); 4],
                ..Default::default()
            }),
            truncated: false,
        };
        assert!(big.shrink());
        assert_eq!(big.reading.as_ref().unwrap().forecast.len(), 2);
        assert!(!WeatherView::default().shrink());

        let mut cache = ViewCache::new();
        assert!(cache.weather().is_none());
        assert_eq!(
            cache.apply(&snap("weather", 1, r#"{"reading":null}"#)),
            ViewOutcome::Updated(TopicId::Weather)
        );
        assert_eq!(cache.weather(), Some(&WeatherView::default()));
        assert!(cache.status().is_none());
    }

    #[test]
    fn metrics_bodies_tolerate_the_future_and_shrink_samples_before_targets() {
        let view: MetricsView = serde_json::from_str(
            r#"{"targets":[{"name":"a","health":"flapping","samples":[{"name":"x","value":1.5}]}]}"#,
        )
        .unwrap();
        assert_eq!(view.targets[0].health, MetricHealthView::Error);
        assert_eq!(view.targets[0].samples[0].value, 1.5);
        assert_eq!(TopicId::parse("metrics"), TopicId::Metrics);

        let sample = MetricSampleView::default();
        let mut big = MetricsView {
            targets: vec![
                MetricTargetView {
                    samples: vec![sample.clone(); 4],
                    ..Default::default()
                };
                2
            ],
            truncated: false,
        };
        assert!(big.shrink());
        assert_eq!(big.targets[0].samples.len(), 2, "samples go first");
        assert_eq!(big.targets.len(), 2);
        let mut bare = MetricsView {
            targets: vec![MetricTargetView::default(); 4],
            truncated: false,
        };
        assert!(bare.shrink());
        assert_eq!(bare.targets.len(), 2, "then whole targets");
        assert!(!MetricsView::default().shrink());

        let mut cache = ViewCache::new();
        assert!(cache.metrics().is_none());
        assert_eq!(
            cache.apply(&snap("metrics", 1, r#"{"targets":[]}"#)),
            ViewOutcome::Updated(TopicId::Metrics)
        );
        assert_eq!(cache.metrics(), Some(&MetricsView::default()));
    }

    #[test]
    fn usage_bodies_default_tolerate_the_future_and_shrink_least_important_first() {
        let empty: UsageView = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, UsageView::default());
        // A newer daemon's account state and extra fields still decode.
        let body = r#"{"accounts":[{"provider":"claude","state":"throttled","windows":[{"label":"5h","used_percent":12.5,"new":1}]}],"gathered_at":7,"extra":true}"#;
        let view: UsageView = serde_json::from_str(body).unwrap();
        assert_eq!(view.accounts[0].state, UsageStateView::Unavailable);
        assert_eq!(view.accounts[0].windows[0].used_percent, 12.5);
        assert_eq!(view.gathered_at, 7);
        assert_eq!(TopicId::parse("usage"), TopicId::Usage);
        assert_eq!(TopicId::Usage.wire(), "usage");
        assert_eq!(TopicId::Usage.kind(), "usage");

        // The named-aggregate row flattens, as the proxy's own stats JSON does.
        let named: ProxyNamedAggView =
            serde_json::from_str(r#"{"name":"anthropic","requests":3,"cost_usd":1.5}"#).unwrap();
        assert_eq!(named.name, "anthropic");
        assert_eq!(named.agg.requests, 3);

        let point = UsageSamplePoint {
            at: 1,
            used_percent: 2.0,
        };
        let mut big = UsageView {
            accounts: vec![UsageAccountView::default(); 4],
            history: [("a#5h".to_owned(), vec![point; 4])].into(),
            tokens: Some(UsageTokensView {
                by_day: [("2026-01-02".to_owned(), TranscriptTokensView::default())].into(),
                ..Default::default()
            }),
            proxy_spend: Some(ProxySpendView {
                by_backend: vec![ProxyNamedAggView::default(); 4],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(big.shrink());
        assert_eq!(big.history["a#5h"].len(), 2, "history points go first");
        assert!(big.shrink());
        assert_eq!(big.history["a#5h"].len(), 1);
        big.history.get_mut("a#5h").unwrap().clear();
        assert!(big.shrink());
        assert!(big.history.is_empty(), "then the whole history");
        assert!(big.shrink());
        assert!(
            big.tokens.as_ref().unwrap().by_day.is_empty(),
            "then buckets"
        );
        assert!(big.shrink());
        assert_eq!(big.proxy_spend.as_ref().unwrap().by_backend.len(), 2);
        // Drain the proxy rows, then accounts are all that is left to cut.
        while !big.proxy_spend.as_ref().unwrap().by_backend.is_empty() {
            assert!(big.shrink());
        }
        assert!(big.shrink());
        assert_eq!(big.accounts.len(), 2, "accounts last");
        assert!(!UsageView::default().shrink());

        let mut cache = ViewCache::new();
        assert!(cache.usage().is_none());
        assert_eq!(
            cache.apply(&snap("usage", 1, r#"{"gathered_at":9}"#)),
            ViewOutcome::Updated(TopicId::Usage)
        );
        assert_eq!(cache.usage().map(|v| v.gathered_at), Some(9));
    }
}
