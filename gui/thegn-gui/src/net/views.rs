//! The chrome data model: what the app draws the sidebar, masthead counts and
//! panel from, independent of how it arrived.
//!
//! These are the GUI's *own* types. The daemon's view-stream wire types
//! (`thegn_proto::view`) are converted into them in exactly one place, the
//! adapter `live::views`, so a change to the wire (per-section panel topics,
//! an epoch, renumbered frames) is a contained edit there and never reaches
//! the store, the zones or the tests.
//!
//! Three rules every consumer follows:
//!
//! - **Every body replaces the whole topic.** There is no patch to apply and
//!   nothing is merged; a body that is older than the one held is dropped
//!   ([`crate::app::view_store`]).
//! - **Unknown is tolerated.** A topic or a panel section this build does not
//!   know is [`Topic::Other`] / [`ViewBody::Unknown`]: kept out of the store,
//!   never an error.
//! - **No delivery semantics leak.** Nothing here depends on queues, lag or
//!   resnapshot timing; a driver that coalesces or repeats bodies is fine.

use std::collections::HashMap;

use thegn_client::SessionInfo;
use thegn_proto::control_dto::WorktreeInfo;
use thegn_proto::view::{PipelineView, SharesView};

use super::facts::{MetricsFacts, PluginsFacts, UsageFacts, WeatherFacts};
use super::{CiRun, GitStatus, NetEvent, PanelData, PanelErr, PrInfo};
use crate::sidebar_state::SidebarDetail;

/// Which part of a worktree's panel a topic carries. The daemon publishes the
/// whole panel as one topic today; the sections are how it will be split
/// (`panel:<worktree>:<section>`), so zones key on the worktree only and never
/// on this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PanelSection {
    /// Git, pull request and CI together.
    Whole,
    /// Changed files.
    Git,
    /// The pull request.
    Pr,
    /// CI runs.
    Ci,
    /// PR review conversation and threads.
    Review,
}

/// The name of one chrome topic.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Topic {
    /// The daemon's session roster.
    Sessions,
    /// The registered worktrees.
    Worktrees,
    /// Daemon identity and counters.
    Status,
    /// Per-worktree badges, folders, pins and templates (proposed topic
    /// `sidebar`, advertised as `sidebar.v1`).
    Sidebar,
    /// The weather reading for the service's configured location.
    Weather,
    /// The latest scrape of the service's `[metrics]` targets.
    Metrics,
    /// AI-account rate-limit windows.
    Usage,
    /// One monthly calendar projection.
    Calendar { year: i32, month: u32 },
    /// The agent pipeline roster.
    Pipeline,
    /// Active ingress shares and port forwards.
    Shares,
    /// The daemon's notification inbox.
    Notifications,
    /// The daemon's normal keybinding overrides.
    Config,
    /// The plugin runtime's counters and status-bar segments (`plugins.v1`).
    Plugins,
    /// One worktree's panel (or one section of it).
    Panel {
        /// The worktree (its path; an opaque id once the daemon has them).
        worktree: String,
        /// Which part.
        section: PanelSection,
    },
    /// A topic this build does not know, by its wire name.
    Other(String),
}

impl Topic {
    /// The whole panel of `worktree`.
    pub fn panel(worktree: impl Into<String>) -> Self {
        Self::Panel {
            worktree: worktree.into(),
            section: PanelSection::Whole,
        }
    }

    /// The worktree a panel topic is about.
    pub fn worktree(&self) -> Option<&str> {
        match self {
            Self::Panel { worktree, .. } => Some(worktree),
            _ => None,
        }
    }

    /// Whether this build knows the topic.
    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Other(_))
    }
}

impl std::fmt::Display for Topic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sessions => f.write_str("sessions"),
            Self::Worktrees => f.write_str("worktrees"),
            Self::Status => f.write_str("status"),
            Self::Sidebar => f.write_str("sidebar"),
            Self::Weather => f.write_str("weather"),
            Self::Metrics => f.write_str("metrics"),
            Self::Usage => f.write_str("usage"),
            Self::Calendar { year, month } => write!(f, "calendar:{year:04}-{month:02}"),
            Self::Pipeline => f.write_str("pipeline"),
            Self::Shares => f.write_str("shares"),
            Self::Notifications => f.write_str("notifications"),
            Self::Config => f.write_str("config"),
            Self::Plugins => f.write_str("plugins"),
            Self::Panel { worktree, section } => write!(f, "panel:{worktree}:{section:?}"),
            Self::Other(raw) => f.write_str(raw),
        }
    }
}

/// The daemon's identity and counters, as the masthead may show them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusSummary {
    /// The daemon's version string.
    pub daemon_version: String,
    /// Its instance id.
    pub daemon_id: String,
    /// Sessions it holds (live and retained).
    pub session_count: u32,
    /// Whether it accepts new sessions.
    pub accepting: bool,
}

/// One panel body: the whole panel, or one section of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelPart {
    /// Git, pull request and CI.
    Whole(PanelData),
    /// Changed files.
    Git(Result<GitStatus, PanelErr>),
    /// The pull request.
    Pr(Result<Option<PrInfo>, PanelErr>),
    /// CI runs.
    Ci(Result<Vec<CiRun>, PanelErr>),
}

/// A topic's whole current value.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewBody {
    /// The roster.
    Sessions(Vec<SessionInfo>),
    /// The worktrees.
    Worktrees(Vec<WorktreeInfo>),
    /// Daemon identity.
    Status(StatusSummary),
    /// A panel body.
    Panel(PanelPart),
    /// The sidebar's detail.
    Sidebar(SidebarDetail),
    /// The weather reading (`None`: weather is off or nothing was fetched).
    Weather(Option<WeatherFacts>),
    /// The metrics scrape.
    Metrics(MetricsFacts),
    /// AI usage.
    Usage(UsageFacts),
    /// One calendar month as published by the daemon.
    Calendar(Box<thegn_proto::view::CalendarView>),
    /// Pipeline runs.
    Pipeline(PipelineView),
    /// Share and port-forward endpoints.
    Shares(SharesView),
    /// Notifications from the daemon.
    Notifications(NotificationsData),
    /// Full daemon keybinding projection.
    Config(ConfigData),
    /// Plugin status-bar segments.
    Plugins(PluginsFacts),
    /// Rich PR review details for one worktree.
    PanelReview(Box<crate::net::review::ReviewSnapshot>),
    /// A body of a topic this build does not know; never stored.
    Unknown,
    /// The daemon's body for a topic this build knows could not be decoded
    /// (a newer daemon). Not a body the store keeps: it marks the topic
    /// unreadable, so the surface says so instead of loading or showing
    /// nothing (see [`crate::app::view_store::ViewStore::unreadable`]).
    Malformed,
}

/// The daemon's resolved `[theme]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonTheme {
    /// The preset or user theme it selected.
    pub name: String,
    /// Its colours, overrides applied. Boxed to keep [`ViewBody`] small.
    pub palette: Box<thegn_proto::theme::Palette>,
}

/// Normal daemon keybinds, retaining precedence layers when sent by a current
/// daemon and the flattened map for older daemon compatibility, and the
/// daemon's theme.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigData {
    pub keybinds: std::collections::BTreeMap<String, String>,
    pub keybind_layers: Vec<std::collections::BTreeMap<String, String>>,
    pub worktree_keybind_layers:
        std::collections::BTreeMap<String, Vec<std::collections::BTreeMap<String, String>>>,
    /// `None` from a daemon that sends no theme this build understands.
    pub theme: Option<DaemonTheme>,
}

/// Notification rows and their authoritative unread total.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotificationsData {
    pub items: Vec<NotificationData>,
    pub unread: u32,
    pub truncated: bool,
}

/// One daemon notification row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotificationData {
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

/// Numbers bodies for the drivers that *make* topics out of something else
/// (the demo, and the poll path against a daemon without `views.v1`): each
/// topic's revision starts at 1 and rises by one per published body, so the
/// store treats them exactly like a daemon's.
#[derive(Debug)]
pub struct Publisher {
    epoch: u64,
    revs: HashMap<Topic, u64>,
    /// Bodies say they are live (`stale: Some(false)`), as a daemon that
    /// reports freshness does; off, they say nothing, as an older one.
    reports_freshness: bool,
}

impl Publisher {
    /// A publisher whose bodies carry `epoch`.
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch,
            revs: HashMap::new(),
            reports_freshness: false,
        }
    }

    /// The same publisher, reporting every body as live: what the demo uses,
    /// so a surface does not warn that freshness is "not reported".
    pub fn reporting_freshness(mut self) -> Self {
        self.reports_freshness = true;
        self
    }

    /// The event carrying `body` as the next revision of `topic`.
    pub fn publish(&mut self, topic: Topic, body: ViewBody) -> NetEvent {
        let rev = self.revs.entry(topic.clone()).or_insert(0);
        *rev += 1;
        NetEvent::View {
            topic,
            epoch: self.epoch,
            rev: *rev,
            stale: self.reports_freshness.then_some(false),
            stale_since_ms: None,
            body,
        }
    }

    /// The roster as the next `sessions` revision.
    pub fn sessions(&mut self, roster: Vec<SessionInfo>) -> NetEvent {
        self.publish(Topic::Sessions, ViewBody::Sessions(roster))
    }

    /// The worktrees as the next `worktrees` revision.
    pub fn worktrees(&mut self, list: Vec<WorktreeInfo>) -> NetEvent {
        self.publish(Topic::Worktrees, ViewBody::Worktrees(list))
    }

    /// `detail` as the next `sidebar` revision.
    pub fn sidebar(&mut self, detail: SidebarDetail) -> NetEvent {
        self.publish(Topic::Sidebar, ViewBody::Sidebar(detail))
    }

    /// `data` as the next revision of `worktree`'s whole panel.
    pub fn panel(&mut self, worktree: &str, data: PanelData) -> NetEvent {
        self.publish(
            Topic::panel(worktree),
            ViewBody::Panel(PanelPart::Whole(data)),
        )
    }

    /// Forget `topic`'s numbering (it was ended): a later body starts at 1.
    pub fn end(&mut self, topic: &Topic) {
        self.revs.remove(topic);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_publisher_numbers_each_topic_on_its_own() {
        let mut p = Publisher::new(3);
        let rev = |e: NetEvent| match e {
            NetEvent::View { rev, epoch, .. } => (epoch, rev),
            other => panic!("{other:?}"),
        };
        assert_eq!(rev(p.sessions(vec![])), (3, 1));
        assert_eq!(rev(p.sessions(vec![])), (3, 2));
        assert_eq!(rev(p.worktrees(vec![])), (3, 1));
        p.end(&Topic::Sessions);
        assert_eq!(
            rev(p.sessions(vec![])),
            (3, 1),
            "an ended topic starts again"
        );
    }

    #[test]
    fn the_demo_publisher_reports_live_data_and_the_plain_one_says_nothing() {
        let stale = |e: NetEvent| match e {
            NetEvent::View { stale, .. } => stale,
            other => panic!("{other:?}"),
        };
        assert_eq!(stale(Publisher::new(1).sessions(vec![])), None);
        assert_eq!(
            stale(Publisher::new(1).reporting_freshness().sessions(vec![])),
            Some(false),
            "no 'freshness is not reported' banner in the demo"
        );
    }

    #[test]
    fn panel_topics_name_their_worktree_and_unknowns_are_not_known() {
        let t = Topic::panel("/w");
        assert_eq!(t.worktree(), Some("/w"));
        assert_eq!(
            t,
            Topic::Panel {
                worktree: "/w".into(),
                section: PanelSection::Whole
            }
        );
        assert!(t.is_known() && !Topic::Other("pins".into()).is_known());
        assert_eq!(Topic::Other("pins".into()).worktree(), None);
    }
}
