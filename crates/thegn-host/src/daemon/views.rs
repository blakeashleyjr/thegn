//! The daemon's view publisher: named, revisioned topics pushed to every
//! subscriber of the control API's view stream (`views.subscribe`).
//!
//! This is the host half of `thegn_proto::view`. The hub is reached through
//! [`thegn_svc::control::ControlApi::subscribe_views`] — the WebSocket route
//! is only one transport over it — so a frontend hosted in-process (the daemon
//! disabled) consumes exactly the frames a remote client does.
//!
//! # Rules
//!
//! - **Subscriber-gated.** A topic costs nothing until a subscription holds it:
//!   its task, its feed receiver, its output watch and its timer all exist
//!   only while at least one subscriber does, and all go when the last leaves.
//!   A subscription's own pump task exists only from its first topic to its
//!   end. With no subscriber the hub runs no task, no timer, no watcher, no
//!   git and no forge call.
//! - **Event-driven, never polled.** A topic is rebuilt because something
//!   poked it: a feed frame its [`TopicSpec`] names, an explicit
//!   [`ViewHub::poke`], a client's `refresh` of a time-driven topic, or session
//!   output under a watched worktree. A rebuild is paced ([`Pacing`]); the
//!   deadline exists only while one is pending.
//! - **Publish only on change.** A build's body is compared with the one
//!   published; an unchanged body bumps nothing and sends nothing. A change
//!   bumps the revision and is offered to every subscriber.
//! - **Latest value, never a queue.** Each subscriber has one slot per held
//!   topic ([`delivery`]); the publisher overwrites it and never waits. A slow
//!   subscriber therefore converges on the newest body by itself, costs one
//!   shared `Arc` per topic, and blocks nobody.
//! - **First paint is instant.** A subscribe to a topic with a published
//!   snapshot answers from it before the subscriber's next read; only the very
//!   first subscriber of a topic waits for a build, and that runs in the
//!   background.
//! - **Paced per key, not per subscription.** The spacing between builds and
//!   the single flight belong to the topic's canonical key ([`Gate`]) and
//!   outlive the topic's task: subscribing, unsubscribing and subscribing again
//!   — or `views.get` in a loop — cannot rebuild faster than the registry row
//!   allows, because a build within `min_interval` of the last is answered from
//!   its cached body. At most [`MAX_CONCURRENT_BUILDS`] builds run at once
//!   across every topic.
//! - **Identity.** Frames carry the hub's `epoch` (one per daemon instance)
//!   and the topic's `incarnation` (one per life of the topic), so a client
//!   can tell a restarted daemon, or a topic created again, from a continuing
//!   revision chain.
//!
//! Adding a topic is one [`REGISTRY`] row (its kind, pacing and feed trigger)
//! plus one arm in [`ServiceBuilder::build`].

mod delivery;
mod persistence;

use super::git_facts_watch::{GitFactsWatch, OnChange};

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use thegn_core::control_wire::EventFrame;
use thegn_core::store::{AutomationStore, LeadEventStore};
use thegn_core::view::{
    CiRunView, CiView, FEATURE_CALENDAR_V1, FEATURE_VIEWS_V1, GitFileView, GitStatusView,
    MAX_TOPICS_PER_CONNECTION, PanelSection, PrView, Section, SessionsView, SidebarFolderView,
    SidebarPrView, SidebarView, SidebarWorkspaceView, SidebarWorktreeView, StatusView, TopicId,
    VIEW_SCHEMA, ViewReply, WorktreesView, encode_fitting,
};
use thegn_svc::control::{ControlApi as _, ControlError, ViewControl, ViewSubscription};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::time::Instant;

use self::delivery::{ConnShared, Reserve, Value, spawn_pump};
use self::persistence::SnapshotStore;
use super::service::DaemonService;

/// Frames a subscription's pump may have queued ahead of its consumer. Small
/// on purpose: what waits behind a slow consumer is the newest value in each
/// topic's slot, not a backlog of frames.
const FRAME_QUEUE: usize = 16;

/// Builds the hub runs at once, across every topic and `views.get`. A build
/// can fork collectors, call a provider or run git, so the count is the bound
/// on that work whatever the subscribers do.
const MAX_CONCURRENT_BUILDS: usize = 4;

/// Keys the pacing table remembers. Past it, idle keys are forgotten (oldest
/// first); canonical keys keep the table far below this in practice.
const GATE_CAP: usize = 1024;

/// How long an idle key's pacing is remembered. Longer than any registry
/// `max_wait`, so forgetting a key never lets a build through early.
const GATE_EXPIRY: Duration = Duration::from_secs(300);
/// A worktree roster as `(id, path)` pairs.
pub(crate) type Roster = Vec<(String, String)>;

/// One worktree's sidebar glyph facts: `(dirty, ahead, behind)`.
pub(crate) type GlyphFacts = (u32, u32, u32);

#[derive(Default)]
struct GlyphCache {
    entries: HashMap<String, (u64, GlyphFacts)>,
    generations: HashMap<String, u64>,
    inflight: std::collections::HashSet<String>,
}

/// Refusal notices a subscription may have waiting at once.
const REFUSALS_WAITING: usize = 2 * MAX_TOPICS_PER_CONNECTION;

/// CI runs listed in a panel.
const PANEL_CI_RUNS: usize = 10;

// --- the topic registry ----------------------------------------------------------------

/// When a topic is rebuilt after being poked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pacing {
    /// Quiet time required after the last poke.
    pub debounce: Duration,
    /// Minimum time between two builds starting.
    pub min_interval: Duration,
    /// Longest a pending rebuild may be deferred by a steady stream of pokes.
    pub max_wait: Duration,
}

/// One topic kind: how it is paced and which daemon feed frames poke it.
pub(crate) struct TopicSpec {
    /// [`TopicId::kind`] this row serves.
    pub kind: &'static str,
    pub pacing: Pacing,
    /// Whether the topic listens to the daemon's event feed, and which frames
    /// invalidate it. `None` means it is poked only explicitly.
    pub feed: Option<fn(&EventFrame) -> bool>,
    /// Whether the topic's builder arms a refresh timer
    /// ([`TopicBuilder::next_refresh`]) because its source changes with time
    /// rather than with a daemon event. At most one deadline per topic, armed
    /// only while the topic has a subscriber. Documented in `control-api.md`.
    pub time_driven: bool,
    /// Whether the body is the token's *user's* personal data (a configured
    /// location, calendar accounts) rather than workspace state. Every
    /// read-scoped token can subscribe today; enforcement (a separate scope or
    /// a per-token allowlist) is the security lane's, and this marking is what
    /// it keys on.
    pub user_level: bool,
}

fn registry_changed(frame: &EventFrame) -> bool {
    matches!(frame, EventFrame::Sessions | EventFrame::SessionExit { .. })
}

/// Every topic the daemon serves. Planned rows (`bars`, `pins`, more panel
/// sections) are added here and in [`ServiceBuilder::build`]; see "View stream"
/// in `control-api.md`.
pub(crate) const REGISTRY: &[TopicSpec] = &[
    TopicSpec {
        kind: "sessions",
        pacing: Pacing {
            debounce: Duration::from_millis(40),
            min_interval: Duration::from_millis(100),
            max_wait: Duration::from_millis(500),
        },
        feed: Some(registry_changed),
        time_driven: false,
        user_level: false,
    },
    TopicSpec {
        kind: "worktrees",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(2),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: false,
        user_level: false,
    },
    TopicSpec {
        kind: "panel:git",
        pacing: Pacing {
            debounce: Duration::from_millis(500),
            min_interval: Duration::from_secs(2),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: false,
        user_level: false,
    },
    TopicSpec {
        kind: "panel:pr",
        pacing: Pacing {
            debounce: Duration::from_millis(250),
            min_interval: Duration::from_secs(15),
            max_wait: Duration::from_secs(60),
        },
        feed: None,
        time_driven: true,
        user_level: false,
    },
    TopicSpec {
        kind: "panel:review",
        pacing: Pacing {
            debounce: Duration::from_millis(250),
            min_interval: Duration::from_secs(60),
            max_wait: Duration::from_secs(120),
        },
        feed: None,
        time_driven: true,
        user_level: false,
    },
    TopicSpec {
        kind: "panel:ci",
        pacing: Pacing {
            debounce: Duration::from_millis(250),
            min_interval: Duration::from_secs(30),
            max_wait: Duration::from_secs(120),
        },
        feed: None,
        time_driven: true,
        user_level: false,
    },
    TopicSpec {
        kind: "sidebar",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(2),
            max_wait: Duration::from_secs(5),
        },
        feed: Some(registry_changed),
        time_driven: false,
        user_level: false,
    },
    TopicSpec {
        kind: "status",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_millis(500),
            max_wait: Duration::from_secs(2),
        },
        feed: Some(registry_changed),
        time_driven: false,
        user_level: false,
    },
    TopicSpec {
        kind: "config",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_millis(250),
            max_wait: Duration::from_secs(2),
        },
        feed: None,
        time_driven: false,
        // The owner's key configuration and every registered worktree's
        // keybind overlay (so the worktree count and which have repo
        // overlays): personal data, so a read-scoped remote pairing needs the
        // topic grant like `notifications` or `usage`. Local and in-process
        // callers are unrestricted.
        user_level: true,
    },
    // A scrape pass per build, on the configured interval while subscribed
    // (`TopicBuilder::next_refresh`). Targets are workspace services, so the
    // body is not user-level data.
    TopicSpec {
        kind: "metrics",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(1),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: true,
        user_level: false,
    },
    // Time-driven, not feed-driven: the producer reads a cache and refreshes it
    // on the configured interval (`TopicBuilder::next_refresh`), so a poke is
    // rare and a build is cheap. Spacing builds 10 s apart bounds a flapping
    // config reload.
    TopicSpec {
        kind: "weather",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(10),
            max_wait: Duration::from_secs(30),
        },
        feed: None,
        time_driven: true,
        user_level: true,
    },
    // Account usage: a gather per build (file reads, and the provider when
    // `[usage] allow_network`), on the configured poll interval while
    // subscribed. 10 s spacing bounds a flapping config reload and the
    // re-subscribe a client uses to ask for a refresh. The body carries
    // emails, organizations and credential homes: user-level data.
    TopicSpec {
        kind: "usage",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(10),
            max_wait: Duration::from_secs(30),
        },
        feed: None,
        time_driven: true,
        user_level: true,
    },
    TopicSpec {
        kind: "notifications",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(1),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: false,
        user_level: true,
    },
    // Provider-backed cache reads are refreshed only while a month is held.
    // The body contains personal calendar data, and providers may be remote.
    TopicSpec {
        kind: "calendar",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(60),
            max_wait: Duration::from_secs(120),
        },
        feed: None,
        time_driven: true,
        user_level: true,
    },
    // Database-backed and EVENT-driven: the body is a pure function of the
    // dispatch roster (no clock; a client derives ages from the stamps), so
    // there is no timer. It is poked by this daemon's own dispatch verbs and
    // passes, and by `view_db_watch` when another process writes the database.
    TopicSpec {
        kind: "pipeline",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(1),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: false,
        user_level: false,
    },
    // Event-driven like `pipeline`: share and forward rows change only when a
    // writer (the TUI, `thegn share`, `thegn forward`) commits. URLs are
    // sensitive, so the body is user-level.
    TopicSpec {
        kind: "shares",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(1),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: false,
        user_level: true,
    },
    // The service host's containers: one engine listing per build on the
    // blocking pool, re-listed every 5 s while subscribed. Workspace data
    // (it describes the service host), so not user-level.
    TopicSpec {
        kind: "containers",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(2),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: true,
        user_level: false,
    },
    TopicSpec {
        kind: "lead",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(1),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: true,
        user_level: true,
    },
    // Plugin counters and status-bar segments, read from the runtime's
    // published snapshot. Poked by `view_plugins`' watch of the run directory,
    // and rebuilt on a slow timer while subscribed so a runtime that died is
    // noticed. Segment text is whatever a plugin chose to show (an unread
    // count, an account name): user-level.
    TopicSpec {
        kind: "plugins",
        pacing: Pacing {
            debounce: Duration::from_millis(100),
            min_interval: Duration::from_secs(1),
            max_wait: Duration::from_secs(5),
        },
        feed: None,
        time_driven: true,
        user_level: true,
    },
];

pub(crate) fn spec_for(topic: &TopicId) -> Option<&'static TopicSpec> {
    if !topic.is_known() {
        return None;
    }
    let kind = match topic {
        TopicId::Panel(_) => "panel:git",
        TopicId::PanelSection { section, .. } => match section {
            PanelSection::Git => "panel:git",
            PanelSection::Pr => "panel:pr",
            PanelSection::Review => "panel:review",
            PanelSection::Ci => "panel:ci",
        },
        _ => topic.kind(),
    };
    REGISTRY.iter().find(|spec| spec.kind == kind)
}

// --- pacing (pure) --------------------------------------------------------------------------

/// The pending-rebuild state of one topic, on a millisecond clock the caller
/// supplies. Pure, so the schedule is unit-tested without time.
#[derive(Debug, Default)]
struct Pacer {
    pending_since: Option<u64>,
    last_poke: u64,
    last_build_start: Option<u64>,
}

impl Pacer {
    fn poke(&mut self, now: u64) {
        self.pending_since.get_or_insert(now);
        self.last_poke = now;
    }

    fn build_started(&mut self, now: u64) {
        self.pending_since = None;
        self.last_build_start = Some(now);
    }

    /// When the pending rebuild may start; `None` while nothing is pending
    /// (so no timer is armed).
    fn deadline(&self, pacing: &Pacing) -> Option<u64> {
        let since = self.pending_since?;
        let quiet = (self.last_poke + millis(pacing.debounce)).min(since + millis(pacing.max_wait));
        let floor = self
            .last_build_start
            .map_or(0, |start| start + millis(pacing.min_interval));
        Some(quiet.max(floor))
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

// --- session output -> panel pokes ----------------------------------------------------------

/// Tells watched worktrees that a session under them produced output.
///
/// Session actors call [`note_output`] on every output chunk. With no panel
/// topic subscribed the cost is one relaxed atomic load.
struct OutputGate {
    /// Retained for resource assertions; hot-path routing is per worktree.
    active: AtomicUsize,
    watched: RwLock<HashMap<String, OutputWatch>>,
}

#[derive(Default)]
struct OutputWatch {
    active: AtomicUsize,
    pokes: Vec<Weak<Notify>>,
    /// Callbacks for subscribers that are not topic tasks (the git facts
    /// watcher). Called after the registry lock is released, so they must be
    /// cheap and never call back into the gate.
    sinks: Vec<Weak<dyn Fn() + Send + Sync>>,
}

static OUTPUT_GATE: LazyLock<OutputGate> = LazyLock::new(|| OutputGate {
    active: AtomicUsize::new(0),
    watched: RwLock::new(HashMap::new()),
});

fn gate_key(path: &str) -> &str {
    if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    }
}

impl OutputGate {
    fn watch(&self, path: &str, notify: Arc<Notify>) {
        let mut watched = self.watched.write().unwrap_or_else(|p| p.into_inner());
        let entry = watched.entry(gate_key(path).to_owned()).or_default();
        entry.active.fetch_add(1, Ordering::Relaxed);
        entry.pokes.push(Arc::downgrade(&notify));
        self.active.fetch_add(1, Ordering::Relaxed);
    }

    fn watch_sink(&self, path: &str, sink: &Arc<dyn Fn() + Send + Sync>) {
        let mut watched = self.watched.write().unwrap_or_else(|p| p.into_inner());
        let entry = watched.entry(gate_key(path).to_owned()).or_default();
        entry.active.fetch_add(1, Ordering::Relaxed);
        entry.sinks.push(Arc::downgrade(sink));
        self.active.fetch_add(1, Ordering::Relaxed);
    }

    fn unwatch_sink(&self, path: &str, sink: &Arc<dyn Fn() + Send + Sync>) {
        let mut watched = self.watched.write().unwrap_or_else(|p| p.into_inner());
        let key = gate_key(path);
        if let Some(entry) = watched.get_mut(key) {
            let before = entry.sinks.len();
            entry
                .sinks
                .retain(|s| s.upgrade().is_some_and(|s| !Arc::ptr_eq(&s, sink)));
            let removed = before - entry.sinks.len();
            if removed > 0 {
                self.active.fetch_sub(removed, Ordering::Relaxed);
                entry.active.fetch_sub(removed, Ordering::Relaxed);
            }
            if entry.pokes.is_empty() && entry.sinks.is_empty() {
                watched.remove(key);
            }
        }
    }

    fn unwatch(&self, path: &str, notify: &Arc<Notify>) {
        let mut watched = self.watched.write().unwrap_or_else(|p| p.into_inner());
        let key = gate_key(path);
        if let Some(entry) = watched.get_mut(key) {
            let before = entry.pokes.len();
            entry
                .pokes
                .retain(|n| n.upgrade().is_some_and(|n| !Arc::ptr_eq(&n, notify)));
            let removed = before - entry.pokes.len();
            if removed > 0 {
                self.active.fetch_sub(removed, Ordering::Relaxed);
                entry.active.fetch_sub(removed, Ordering::Relaxed);
            }
            if entry.pokes.is_empty() && entry.sinks.is_empty() {
                watched.remove(key);
            }
        }
    }

    fn output(&self, worktree: Option<&str>, cwd: Option<&str>) {
        let Some(path) = worktree.or(cwd) else {
            return;
        };
        if self.active.load(Ordering::Relaxed) == 0 {
            return;
        }
        // Resolve the path to its worktree notification while holding only a
        // read lock; cloning the weak handles lets all notifications happen
        // after the registry lock is released.
        let keys: Vec<String> = if worktree.is_some() {
            vec![gate_key(path).to_owned()]
        } else {
            Path::new(path)
                .ancestors()
                .filter_map(Path::to_str)
                .map(|p| gate_key(p).to_owned())
                .collect()
        };
        let (pokes, sinks) = {
            let watched = self.watched.read().unwrap_or_else(|p| p.into_inner());
            let entries = keys
                .iter()
                .filter_map(|key| watched.get(key))
                .filter(|entry| entry.active.load(Ordering::Relaxed) > 0)
                .collect::<Vec<_>>();
            (
                entries
                    .iter()
                    .flat_map(|entry| entry.pokes.iter().filter_map(Weak::upgrade))
                    .collect::<Vec<_>>(),
                entries
                    .iter()
                    .flat_map(|entry| entry.sinks.iter().filter_map(Weak::upgrade))
                    .collect::<Vec<_>>(),
            )
        };
        for notify in pokes {
            notify.notify_one();
        }
        for sink in sinks {
            sink();
        }
    }
}

/// Register a callback for output under `path` (the git facts watcher).
pub(super) fn watch_output_sink(path: &str, sink: &Arc<dyn Fn() + Send + Sync>) {
    OUTPUT_GATE.watch_sink(path, sink);
}

/// Undo [`watch_output_sink`].
pub(super) fn unwatch_output_sink(path: &str, sink: &Arc<dyn Fn() + Send + Sync>) {
    OUTPUT_GATE.unwatch_sink(path, sink);
}

/// A session produced output. `worktree` is its worktree hint, `cwd` its launch
/// directory; either may be under a worktree a panel topic watches.
pub(crate) fn note_output(worktree: Option<&str>, cwd: Option<&str>) {
    OUTPUT_GATE.output(worktree, cwd);
}

// --- builders ---------------------------------------------------------------------------------

/// The outcome of building one topic.
pub(crate) enum Built {
    /// The topic's JSON body, already fitted to one frame.
    Body(String),
    /// The topic does not exist (any more) or is not readable: end it.
    Gone,
    /// The build failed; keep what subscribers hold and try again on the next
    /// poke.
    Failed,
}

/// Produces topic bodies. The daemon's implementation is [`ServiceBuilder`];
/// tests substitute a counting one.
pub(crate) trait TopicBuilder: Send + Sync + 'static {
    fn build<'a>(&'a self, topic: &'a TopicId) -> BoxFuture<'a, Built>;

    /// Optional inexpensive roster read (`(id, path)` pairs), used to seed
    /// panel ids as soon as the hub binds and to refresh them after a roster
    /// change, without starting a topic task. The future yields `None` when
    /// the read failed: a failed read must never be taken for an empty roster,
    /// which would end every panel topic.
    fn seed_roster(&self) -> Option<BoxFuture<'static, Option<Roster>>> {
        None
    }

    /// How long after a build the topic should rebuild on its own, for a topic
    /// whose source changes with time rather than with a daemon event (weather,
    /// usage, fleet). `None` arms no timer: the topic is event-driven. The
    /// timer exists only while the topic has a subscriber (it lives in the
    /// topic's task), so an unsubscribed topic costs nothing.
    fn next_refresh(&self, _topic: &TopicId) -> Option<Duration> {
        None
    }
}

// --- the hub ---------------------------------------------------------------------------------

/// One subscription's interest in a topic.
struct Sub {
    conn: u64,
    shared: Arc<ConnShared>,
}

/// The body a topic last published.
struct Published {
    body: Arc<str>,
    /// A persisted copy served before the first live build; that build always
    /// publishes, so the mark is cleared by the first real frame.
    stale: bool,
    /// When a stale (persisted) copy was written, Unix ms.
    stale_since_ms: Option<u64>,
}

struct TopicState {
    /// The life of this topic inside the hub; revisions restart with each.
    incarnation: u64,
    rev: u64,
    last: Option<Published>,
    subs: Vec<Sub>,
    poke: Arc<Notify>,
    output_path: Option<String>,
    task: tokio::task::AbortHandle,
}

impl TopicState {
    /// What a subscriber is to be handed, if anything is published yet.
    fn value(&self) -> Option<Value> {
        self.last.as_ref().map(|last| Value {
            incarnation: self.incarnation,
            rev: self.rev,
            stale: last.stale,
            stale_since_ms: last.stale_since_ms,
            body: last.body.clone(),
        })
    }
}

/// The pacing and single flight of one canonical topic key. It lives in
/// [`HubInner::gates`], not in the topic's state, so it survives the topic
/// ending: a subscription churning one topic meets the same floor a steady
/// one does.
struct Gate {
    /// Held for the length of a build: concurrent callers queue behind it and
    /// then find the result fresh instead of building again.
    flight: tokio::sync::Mutex<()>,
    warming: AtomicBool,
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    /// When the last build started.
    last_start: Option<Instant>,
    /// The last body a build produced.
    cached: Option<Arc<str>>,
}

/// Who is asking for a build; it decides what a build inside the floor means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
    /// A topic task's first build: a body built within `min_interval` answers
    /// it (the caller then schedules a rebuild at the floor).
    Initial,
    /// A topic task's rebuild: the data changed, so it waits out the floor and
    /// builds; it is never answered from the cache.
    Rebuild,
    /// `views.get`: a fresh body answers it; inside the floor with nothing
    /// cached it fails rather than waiting.
    Get,
}

/// What [`HubInner::paced_build`] produced.
struct Paced {
    built: Built,
    /// The body came from the cache; no build ran.
    from_cache: bool,
}

struct HubInner {
    /// This hub, for the callbacks it hands to threads it owns.
    me: Weak<HubInner>,
    /// Event source for sidebar glyph facts: exists only while the sidebar or a
    /// git panel has subscribers (see `git_facts_watch`).
    git_watch: GitFactsWatch,
    /// Registered paths that are not local checkouts (remote or suspended): no
    /// watch is ever registered for them.
    remote: RwLock<std::collections::HashSet<String>>,
    events: broadcast::Sender<Arc<EventFrame>>,
    builder: OnceLock<Arc<dyn TopicBuilder>>,
    topics: Mutex<HashMap<TopicId, TopicState>>,
    /// Refreshed whenever the worktree roster is rebuilt. Subscription
    /// validation is an in-memory lookup, never a DB read.
    registered: RwLock<HashMap<String, String>>,
    pending_panels: Mutex<Vec<PendingPanel>>,
    roster_refresh: AtomicBool,
    /// Roster reads issued by [`HubInner::reseed_roster`], numbered in issue
    /// order, and the number of the newest one applied: a read that started
    /// later wins however the tasks interleave, so a slow older read can never
    /// put an older roster back.
    roster_issued: AtomicU64,
    roster_applied: Mutex<u64>,
    /// Per-worktree glyph facts the sidebar build reuses, keyed by registered
    /// path. Git events, panel pokes, and roster changes invalidate entries;
    /// elapsed time alone never causes a git read.
    glyphs: Mutex<GlyphCache>,
    /// Pacing per canonical key; see [`Gate`].
    gates: Mutex<HashMap<TopicId, Arc<Gate>>>,
    /// Bounds concurrent builds across every topic.
    builds: tokio::sync::Semaphore,
    next_conn: AtomicU64,
    next_incarnation: AtomicU64,
    /// This hub's identity: stamped on every frame and `views.get` reply.
    epoch: u64,
    queue: usize,
    /// Running subscription pumps.
    pumps: Arc<AtomicUsize>,
    snapshots: SnapshotStore,
}

struct PendingPanel {
    conn: u64,
    shared: Arc<ConnShared>,
    topic: TopicId,
}

/// The daemon's view publisher. Cheap to clone; clones share one hub.
#[derive(Clone)]
pub(crate) struct ViewHub {
    inner: Arc<HubInner>,
}

/// A value that differs between daemon instances: milliseconds since the Unix
/// epoch. Two instances starting in the same millisecond cannot share a
/// socket, so cannot be confused by one client.
fn new_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |since| u64::try_from(since.as_millis()).unwrap_or(1))
        .max(1)
}

impl ViewHub {
    /// A hub whose feed-driven topics follow `events`. It serves nothing until
    /// [`Self::bind`] gives it a builder.
    pub(crate) fn new(events: broadcast::Sender<Arc<EventFrame>>) -> Self {
        Self::with_queue(events, FRAME_QUEUE)
    }

    fn with_queue(events: broadcast::Sender<Arc<EventFrame>>, queue: usize) -> Self {
        Self::with_identity(events, queue, new_epoch())
    }

    /// A hub with an explicit instance identity (tests stand two daemon
    /// instances side by side).
    fn with_identity(events: broadcast::Sender<Arc<EventFrame>>, queue: usize, epoch: u64) -> Self {
        #[cfg(test)]
        let snapshots = SnapshotStore::scratch();
        #[cfg(not(test))]
        let snapshots = SnapshotStore::new(
            thegn_core::util::xdg_state_home()
                .join("thegn")
                .join("view-snapshots"),
        );
        Self::with_identity_and_snapshots(events, queue, epoch, snapshots)
    }

    fn with_identity_and_snapshots(
        events: broadcast::Sender<Arc<EventFrame>>,
        queue: usize,
        epoch: u64,
        snapshots: SnapshotStore,
    ) -> Self {
        let snapshots = snapshots.with_origin_epoch(epoch);
        Self {
            inner: Arc::new_cyclic(|me| HubInner {
                me: me.clone(),
                git_watch: GitFactsWatch::new(),
                remote: RwLock::new(std::collections::HashSet::new()),
                events,
                builder: OnceLock::new(),
                topics: Mutex::new(HashMap::new()),
                registered: RwLock::new(HashMap::new()),
                pending_panels: Mutex::new(Vec::new()),
                roster_refresh: AtomicBool::new(false),
                roster_issued: AtomicU64::new(0),
                roster_applied: Mutex::new(0),
                glyphs: Mutex::new(GlyphCache::default()),
                gates: Mutex::new(HashMap::new()),
                builds: tokio::sync::Semaphore::new(MAX_CONCURRENT_BUILDS),
                next_conn: AtomicU64::new(1),
                next_incarnation: AtomicU64::new(1),
                epoch,
                queue,
                pumps: Arc::new(AtomicUsize::new(0)),
                snapshots,
            }),
        }
    }

    /// Give the hub its builder. Once only; a second call is ignored.
    ///
    /// Binding starts nothing: no task, no read, no timer (an idle host stays
    /// idle). The panel-id registry fills on demand, from the first roster read
    /// a subscriber or a verb causes (see [`Self::roster_changed`] and the
    /// pending resolution of an unknown panel id).
    pub(crate) fn bind(&self, builder: Arc<dyn TopicBuilder>) {
        if self.inner.builder.set(builder).is_err() {
            tracing::debug!(target: "thegn::views", "view hub already bound");
        }
    }

    /// Write every persisted-snapshot body still waiting out its coalescing
    /// window. Called when the daemon stops, so the last change before a quiet
    /// period survives the restart.
    pub(crate) fn flush_snapshots(&self) {
        self.inner.snapshots.flush_pending();
    }

    /// The worktree roster changed (a verb created, removed or renamed a
    /// worktree or workspace): re-read it into the panel-id registry whether
    /// or not anyone follows `worktrees`, then ask the topics that list it to
    /// rebuild. Without the re-read a panel subscribed after the change is
    /// refused until some client happens to build `worktrees`.
    pub(crate) fn roster_changed(&self) {
        self.inner.reseed_roster();
        self.poke(&TopicId::Worktrees);
        self.poke(&TopicId::Sidebar);
    }

    /// Refresh the in-memory panel-id roster from any authoritative roster
    /// read, independently of whether a worktrees stream is subscribed.
    pub(crate) fn register_paths(&self, roster: &[(String, String)]) {
        let next = roster
            .iter()
            .map(|(id, path)| (id.clone(), path.clone()))
            .collect::<HashMap<_, _>>();
        self.inner.set_registered_map(next);
    }

    /// The cached glyph facts of `path`, if present.
    pub(crate) fn glyph_facts(&self, path: &str) -> Option<GlyphFacts> {
        let glyphs = self.inner.glyphs.lock().unwrap_or_else(|p| p.into_inner());
        let key = path_key(path);
        let generation = glyphs.generations.get(&key).copied().unwrap_or_default();
        glyphs
            .entries
            .get(&key)
            .filter(|(cached_generation, _)| *cached_generation == generation)
            .map(|(_, facts)| *facts)
    }

    /// The invalidation generation a blocking Git read must carry back when
    /// storing its result.
    pub(crate) fn glyph_generation(&self, path: &str) -> u64 {
        let key = path_key(path);
        self.inner
            .glyphs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .generations
            .get(&key)
            .copied()
            .unwrap_or_default()
    }

    /// Remember the glyph facts just read for each of `fresh`, and forget
    /// every cached worktree that is no longer in `roster`.
    pub(crate) fn store_glyph_facts<'a>(
        &self,
        fresh: impl IntoIterator<Item = (String, GlyphFacts)>,
        roster: impl IntoIterator<Item = &'a str>,
    ) {
        let mut glyphs = self.inner.glyphs.lock().unwrap_or_else(|p| p.into_inner());
        for (path, facts) in fresh {
            let key = path_key(&path);
            let generation = glyphs.generations.get(&key).copied().unwrap_or_default();
            glyphs.entries.insert(key, (generation, facts));
        }
        let live: std::collections::HashSet<String> = roster.into_iter().map(path_key).collect();
        glyphs.entries.retain(|path, _| live.contains(path));
        glyphs.generations.retain(|path, _| live.contains(path));
        glyphs.inflight.retain(|path| live.contains(path));
    }

    /// Store observations only when no invalidation arrived during their Git
    /// read, and return the observations that remain current.
    #[cfg(test)]
    pub(crate) fn store_glyph_facts_if_current<'a>(
        &self,
        fresh: impl IntoIterator<Item = (String, u64, GlyphFacts)>,
        roster: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, GlyphFacts> {
        let mut glyphs = self.inner.glyphs.lock().unwrap_or_else(|p| p.into_inner());
        let mut accepted = HashMap::new();
        for (path, read_generation, facts) in fresh {
            let key = path_key(&path);
            let generation = glyphs.generations.get(&key).copied().unwrap_or_default();
            if generation == read_generation {
                glyphs.entries.insert(key, (generation, facts));
                accepted.insert(path, facts);
            }
        }
        let live: std::collections::HashSet<String> = roster.into_iter().map(path_key).collect();
        glyphs.entries.retain(|path, _| live.contains(path));
        glyphs.generations.retain(|path, _| live.contains(path));
        glyphs.inflight.retain(|path| live.contains(path));
        accepted
    }

    /// Claim `path` for a background glyph read; false if one is already in flight.
    pub(crate) fn claim_glyph_read(&self, path: &str) -> bool {
        self.inner
            .glyphs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .inflight
            .insert(path_key(path))
    }

    /// Store one background read if no invalidation arrived since `generation`
    /// was taken, and always release the in-flight claim. `None` only releases it.
    pub(crate) fn finish_glyph_read(
        &self,
        path: &str,
        generation: u64,
        facts: Option<GlyphFacts>,
    ) -> bool {
        let key = path_key(path);
        let mut glyphs = self.inner.glyphs.lock().unwrap_or_else(|p| p.into_inner());
        glyphs.inflight.remove(&key);
        if glyphs.generations.get(&key).copied().unwrap_or_default() != generation {
            return false;
        }
        let Some(facts) = facts else { return false };
        glyphs.entries.insert(key, (generation, facts));
        true
    }

    /// Worktree paths with a subscribed panel or panel-section topic.
    pub(crate) fn focused_worktrees(&self) -> std::collections::HashSet<String> {
        let topics = self.inner.lock();
        topics
            .keys()
            .filter_map(|topic| match topic {
                TopicId::Panel(path) => Some(path.clone()),
                TopicId::PanelSection { .. } => self.inner.worktree_path(topic),
                _ => None,
            })
            .collect()
    }

    /// Ask a topic to rebuild (no-op when nobody subscribes to it). A poke of a
    /// worktree's panel also drops that worktree's cached sidebar glyph facts:
    /// the poke means its git state changed.
    pub(crate) fn poke(&self, topic: &TopicId) {
        self.inner.poke(topic);
    }

    /// Record which registered paths are not local checkouts: the git facts
    /// watcher never registers a watch for them.
    pub(crate) fn set_remote_worktrees(&self, remote: std::collections::HashSet<String>) {
        *self
            .inner
            .remote
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = remote;
        let topics = self.inner.lock();
        self.inner.refresh_watch(&topics);
    }

    /// Whether the git facts watcher thread exists.
    #[cfg(test)]
    pub(crate) fn git_watch_running(&self) -> bool {
        self.inner.git_watch.is_running()
    }

    /// Invalidate every held calendar month after its shared configuration or
    /// provider inputs change. No topic is created when no month is subscribed.
    pub(crate) fn poke_calendar_months(&self) {
        let topics = self.inner.lock();
        for (topic, state) in topics.iter() {
            if matches!(topic, TopicId::Calendar { .. }) {
                state.poke.notify_one();
            }
        }
    }

    /// Topics with a running task (tests assert this is zero without
    /// subscribers).
    #[cfg(test)]
    fn active_topics(&self) -> usize {
        self.inner.lock().len()
    }

    /// Subscription pumps running (tests assert a subscription with no topic
    /// has none).
    #[cfg(test)]
    fn active_pumps(&self) -> usize {
        self.inner.pumps.load(Ordering::SeqCst)
    }

    /// Open a subscription: frames out, topic control in. Nothing runs for it
    /// until its first topic is subscribed.
    pub(crate) fn connect(&self) -> ViewSubscription {
        let (tx, rx) = mpsc::channel(self.inner.queue);
        let conn = Conn {
            hub: self.inner.clone(),
            id: self.inner.next_conn.fetch_add(1, Ordering::Relaxed),
            shared: ConnShared::new(self.inner.epoch),
            frames: Mutex::new(Some(tx)),
        };
        ViewSubscription {
            frames: rx,
            control: Box::new(conn),
        }
    }

    /// One topic's current body: the published snapshot when it is streamed,
    /// otherwise a single build (incarnation and revision 0 — nothing to order
    /// against).
    pub(crate) async fn get(&self, topic: &TopicId) -> Result<ViewReply, ControlError> {
        let Some(topic) = self.inner.resolve_topic(topic) else {
            return Err(ControlError::NotFound(format!("view topic {topic}")));
        };
        if spec_for(&topic).is_none() {
            return Err(ControlError::NotFound(format!("view topic {topic}")));
        }
        let published = {
            let topics = self.inner.lock();
            topics.get(&topic).and_then(|state| {
                state
                    .last
                    .as_ref()
                    .filter(|last| !last.stale)
                    .map(|last| (state.incarnation, state.rev, last.body.clone()))
            })
        };
        let (incarnation, rev, body, stale, stale_since_ms) = match published {
            Some((incarnation, rev, body)) => (incarnation, rev, body.to_string(), false, None),
            None => {
                if self.inner.builder.get().is_none() {
                    return Err(ControlError::Unavailable("view hub is not bound".into()));
                }
                // A get never leaves a task parked behind a slow in-flight
                // build. It either gets the gate's fresh cache, completes a
                // bounded build, or falls back to the persisted stale body.
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    self.inner.paced_build(&topic, Caller::Get),
                )
                .await
                {
                    Ok(Paced {
                        built: Built::Body(body),
                        ..
                    }) => (0, 0, body, false, None),
                    Ok(Paced {
                        built: Built::Gone, ..
                    }) => {
                        return Err(ControlError::NotFound(format!("view topic {topic}")));
                    }
                    result => {
                        let path = self.inner.snapshots.path(&topic);
                        let snapshot = match tokio::task::spawn_blocking(move || {
                            SnapshotStore::load_path(&path)
                        })
                        .await
                        {
                            Ok(snapshot) => snapshot,
                            Err(error) => {
                                tracing::debug!(target: "thegn::views", %error, %topic, "warm view snapshot read task failed");
                                None
                            }
                        };
                        if let Some(loaded) = snapshot {
                            self.inner.warm_once(topic.clone());
                            (0, 0, loaded.body, true, loaded.written_at_ms)
                        } else if result.is_err() {
                            return Err(ControlError::Unavailable(format!(
                                "view topic {topic} build timed out"
                            )));
                        } else {
                            return Err(ControlError::Unavailable(format!(
                                "view topic {topic} could not be built"
                            )));
                        }
                    }
                }
            }
        };
        let body = serde_json::from_str(&body)
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("view body: {e}")))?;
        Ok(ViewReply {
            topic,
            epoch: self.inner.epoch,
            incarnation,
            rev,
            schema: VIEW_SCHEMA,
            stale,
            stale_since_ms,
            body,
        })
    }
}

impl HubInner {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<TopicId, TopicState>> {
        self.topics.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn poke(&self, topic: &TopicId) {
        self.forget_glyphs_of(topic);
        let Some(topic) = self.resolve_topic(topic) else {
            return;
        };
        let topics = self.lock();
        if let Some(state) = topics.get(&topic) {
            state.poke.notify_one();
        }
    }

    /// A worktree's git state changed (a file event, or its pane went quiet):
    /// forget its glyph facts and rebuild what shows them.
    fn git_changed(&self, path: &str) {
        self.poke(&TopicId::Panel(path.to_owned()));
        self.poke(&TopicId::Sidebar);
        self.poke(&TopicId::Worktrees);
    }

    /// The worktrees a git facts watch is wanted for, given the live topics:
    /// every local registered worktree while the sidebar is subscribed, plus
    /// each subscribed git panel's own. Empty means no watcher at all.
    fn watch_interest(
        &self,
        topics: &HashMap<TopicId, TopicState>,
    ) -> std::collections::HashSet<String> {
        let mut want = std::collections::HashSet::new();
        if topics.contains_key(&TopicId::Sidebar) {
            want.extend(
                self.registered
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .values()
                    .cloned(),
            );
        }
        for topic in topics.keys() {
            if matches!(
                topic,
                TopicId::PanelSection {
                    section: PanelSection::Git,
                    ..
                }
            ) && let Some(path) = self.worktree_path(topic)
            {
                want.insert(path);
            }
        }
        let remote = self
            .remote
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        want.retain(|path| !remote.contains(path));
        want
    }

    /// Bring the git facts watcher in line with the live topics.
    fn refresh_watch(&self, topics: &HashMap<TopicId, TopicState>) {
        let want = self.watch_interest(topics);
        let me = self.me.clone();
        let newly_watched = self
            .git_watch
            .reconcile_and_report(want, move || -> OnChange {
                Arc::new(move |path: &str| {
                    if let Some(hub) = me.upgrade() {
                        hub.git_changed(path);
                    }
                })
            });
        if !newly_watched.is_empty() {
            let mut glyphs = self.glyphs.lock().unwrap_or_else(|p| p.into_inner());
            for path in newly_watched {
                let key = path_key(&path);
                let generation = glyphs.generations.entry(key.clone()).or_default();
                *generation = generation.wrapping_add(1);
                glyphs.entries.remove(&key);
            }
        }
    }

    /// Drop the cached glyph facts of the worktree `topic` is a panel of.
    fn forget_glyphs_of(&self, topic: &TopicId) {
        let path = match topic {
            TopicId::Panel(path) => Some(path.clone()),
            TopicId::PanelSection {
                section: PanelSection::Git,
                ..
            } => self.worktree_path(topic),
            _ => None,
        };
        if let Some(path) = path {
            let key = path_key(&path);
            let mut glyphs = self.glyphs.lock().unwrap_or_else(|p| p.into_inner());
            let generation = glyphs.generations.entry(key.clone()).or_default();
            *generation = generation.wrapping_add(1);
            glyphs.entries.retain(|cached, _| path_key(cached) != key);
        }
    }

    /// Re-read the roster from the builder's cheap source and register it.
    /// Reads are applied in issue order (see [`HubInner::roster_issued`]); a
    /// failed read changes nothing.
    fn reseed_roster(self: &Arc<Self>) {
        let Some(seed) = self.builder.get().and_then(|builder| builder.seed_roster()) else {
            return;
        };
        let issued = self.roster_issued.fetch_add(1, Ordering::AcqRel) + 1;
        let inner = self.clone();
        drop(tokio::spawn(async move {
            let Some(roster) = seed.await else {
                return;
            };
            let mut applied = inner
                .roster_applied
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if issued > *applied {
                *applied = issued;
                inner.set_registered_map(roster.into_iter().collect());
            }
        }));
    }

    /// The gate of `topic`'s canonical key, created on first use. The table is
    /// bounded: past [`GATE_CAP`] keys, those nobody is using and that have
    /// been idle for [`GATE_EXPIRY`] are forgotten, and if that is not enough
    /// every idle key is.
    fn gate(&self, topic: &TopicId) -> Arc<Gate> {
        let mut gates = self.gates.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(gate) = gates.get(topic) {
            return gate.clone();
        }
        if gates.len() >= GATE_CAP {
            let now = Instant::now();
            let idle = |gate: &Arc<Gate>, expired_only: bool| {
                Arc::strong_count(gate) == 1
                    && (!expired_only
                        || gate
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .last_start
                            .is_none_or(|start| {
                                now.saturating_duration_since(start) >= GATE_EXPIRY
                            }))
            };
            gates.retain(|_, gate| !idle(gate, true));
            if gates.len() >= GATE_CAP {
                gates.retain(|_, gate| !idle(gate, false));
            }
        }
        let gate = Arc::new(Gate {
            flight: tokio::sync::Mutex::new(()),
            warming: AtomicBool::new(false),
            state: Mutex::new(GateState::default()),
        });
        gates.insert(topic.clone(), gate.clone());
        gate
    }

    /// At most one detached warm-up exists per key, even under a stream of
    /// stale-snapshot gets.
    fn warm_once(self: &Arc<Self>, topic: TopicId) {
        let gate = self.gate(&topic);
        if gate.warming.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = self.clone();
        drop(tokio::spawn(async move {
            let result = inner.paced_build(&topic, Caller::Rebuild).await;
            if let Built::Body(body) = result.built {
                inner.snapshots.schedule(topic.clone(), Arc::from(body));
            }
            gate.warming.store(false, Ordering::Release);
        }));
    }

    /// Build `topic` under its key's pacing and single flight (see [`Gate`] and
    /// [`Caller`]). Concurrent callers queue on the flight lock and then find
    /// the result fresh; the build itself waits for one of
    /// [`MAX_CONCURRENT_BUILDS`] permits. Cancel-safe: dropping the future
    /// releases the lock and the permit (a blocking pass already started runs
    /// to its end).
    async fn paced_build(&self, topic: &TopicId, caller: Caller) -> Paced {
        let (Some(builder), Some(spec)) = (self.builder.get(), spec_for(topic)) else {
            return Paced {
                built: Built::Gone,
                from_cache: false,
            };
        };
        let gate = self.gate(topic);
        let floor = spec.pacing.min_interval;
        loop {
            let flight = gate.flight.lock().await;
            let now = Instant::now();
            let (until, cached) = {
                let state = gate.state.lock().unwrap_or_else(|p| p.into_inner());
                match state.last_start {
                    Some(start) if now < start + floor => {
                        (Some(start + floor), state.cached.clone())
                    }
                    _ => (None, None),
                }
            };
            if let Some(until) = until {
                match (caller, cached) {
                    (Caller::Initial | Caller::Get, Some(body)) => {
                        return Paced {
                            built: Built::Body(body.to_string()),
                            from_cache: true,
                        };
                    }
                    (Caller::Get, None) => {
                        return Paced {
                            built: Built::Failed,
                            from_cache: false,
                        };
                    }
                    (Caller::Initial | Caller::Rebuild, _) => {
                        // Wait the floor out without holding the flight, so a
                        // `get` is not parked behind a sleeping task.
                        drop(flight);
                        tokio::time::sleep_until(until).await;
                        continue;
                    }
                }
            }
            let Ok(_permit) = self.builds.acquire().await else {
                return Paced {
                    built: Built::Failed,
                    from_cache: false,
                };
            };
            gate.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .last_start = Some(Instant::now());
            let built = builder.build(topic).await;
            let mut state = gate.state.lock().unwrap_or_else(|p| p.into_inner());
            match &built {
                Built::Body(body) => state.cached = Some(Arc::from(body.as_str())),
                Built::Gone => state.cached = None,
                Built::Failed => {}
            }
            return Paced {
                built,
                from_cache: false,
            };
        }
    }

    /// Register `conn` for `topic`, starting the topic's task if this is its
    /// first subscriber. A topic with a published body is offered to the
    /// subscriber at once; a re-subscribe resends it as a snapshot.
    fn add_sub(self: &Arc<Self>, conn: u64, shared: &Arc<ConnShared>, topic: &TopicId) {
        let Some(spec) = spec_for(topic) else {
            return;
        };
        let mut topics = self.lock();
        if let Some(state) = topics.get_mut(topic) {
            state.subs.retain(|s| s.conn != conn);
            state.subs.push(Sub {
                conn,
                shared: shared.clone(),
            });
            shared.resync(topic, state.value());
            return;
        }
        let poke = Arc::new(Notify::new());
        let incarnation = self.next_incarnation.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(
            target: "thegn::views",
            %topic,
            incarnation,
            time_driven = spec.time_driven,
            user_level = spec.user_level,
            "topic started"
        );
        let output_path = match topic {
            TopicId::PanelSection {
                section: PanelSection::Git,
                ..
            } => self.worktree_path(topic),
            _ => None,
        };
        if let Some(path) = &output_path {
            OUTPUT_GATE.watch(path, poke.clone());
        }
        let task = tokio::spawn(topic_task(self.clone(), topic.clone(), spec, poke.clone()))
            .abort_handle();
        topics.insert(
            topic.clone(),
            TopicState {
                incarnation,
                rev: 0,
                last: None,
                subs: vec![Sub {
                    conn,
                    shared: shared.clone(),
                }],
                poke,
                output_path,
                task,
            },
        );
        if matches!(
            topic,
            TopicId::Sidebar
                | TopicId::PanelSection {
                    section: PanelSection::Git,
                    ..
                }
        ) {
            self.refresh_watch(&topics);
        }
        shared.resync(topic, None);
        self.load_warm_snapshot(topic.clone(), incarnation);
    }

    fn load_warm_snapshot(self: &Arc<Self>, topic: TopicId, incarnation: u64) {
        let path = self.snapshots.path(&topic);
        let inner = self.clone();
        drop(tokio::spawn(async move {
            let loaded = tokio::task::spawn_blocking(move || SnapshotStore::load_path(&path)).await;
            let Ok(Some(loaded)) = loaded else {
                return;
            };
            let mut topics = inner.lock();
            let Some(state) = topics.get_mut(&topic) else {
                return;
            };
            if state.incarnation != incarnation || state.value().is_some() {
                return;
            }
            let value = Value {
                incarnation,
                rev: 0,
                stale: true,
                stale_since_ms: loaded.written_at_ms,
                body: Arc::from(loaded.body),
            };
            for sub in &state.subs {
                sub.shared.resync(&topic, Some(value.clone()));
            }
        }));
    }

    fn remove_sub(&self, conn: u64, topic: &TopicId) {
        let mut topics = self.lock();
        let Some(state) = topics.get_mut(topic) else {
            return;
        };
        state.subs.retain(|s| s.conn != conn);
        if state.subs.is_empty() {
            self.end_topic(&mut topics, topic);
        }
    }

    /// Drop a topic's state and stop everything running for it.
    fn end_topic(&self, topics: &mut HashMap<TopicId, TopicState>, topic: &TopicId) {
        if let Some(state) = topics.remove(topic) {
            state.task.abort();
            if let Some(path) = state.output_path {
                OUTPUT_GATE.unwatch(&path, &state.poke);
            }
            self.refresh_watch(topics);
        }
    }

    /// Fold a build into the topic and offer it to every subscriber. `false`
    /// when the topic has ended and its task should stop.
    fn publish(&self, topic: &TopicId, built: Built) -> bool {
        let mut topics = self.lock();
        let Some(state) = topics.get_mut(topic) else {
            return false;
        };
        let body = match built {
            Built::Failed => return true,
            Built::Gone => {
                let incarnation = state.incarnation;
                for sub in &state.subs {
                    sub.shared.offer_gone(topic, incarnation);
                }
                self.end_topic(&mut topics, topic);
                return false;
            }
            Built::Body(body) => body,
        };
        // A persisted copy is never "the same": the first live build confirms
        // it with a frame whatever its content.
        let changed = state
            .last
            .as_ref()
            .is_none_or(|last| last.stale || *last.body != *body);
        if changed {
            state.rev += 1;
            state.last = Some(Published {
                body: Arc::from(body),
                stale: false,
                stale_since_ms: None,
            });
        }
        if changed && let Some(published) = &state.last {
            self.snapshots
                .schedule(topic.clone(), published.body.clone());
        }
        let git_panel = matches!(
            topic,
            TopicId::PanelSection {
                section: PanelSection::Git,
                ..
            }
        );
        if git_panel {
            // A git rebuild is itself an event that may have refreshed refs
            // without changing the file-list body (for example, an ahead/
            // behind-only change).
            self.forget_glyphs_of(topic);
        }
        let should_poke_sidebar =
            git_panel || (changed && matches!(topic, TopicId::PanelSection { .. }));
        if changed && let Some(value) = state.value() {
            // One `Arc` clone per subscriber, under the lock: no body is copied
            // and no subscriber is waited for.
            state.subs.retain(|sub| {
                if sub.shared.is_closed() {
                    return false;
                }
                sub.shared.offer(topic, value.clone());
                true
            });
        }
        if state.subs.is_empty() {
            self.end_topic(&mut topics, topic);
            return false;
        }
        if should_poke_sidebar && let Some(sidebar) = topics.get(&TopicId::Sidebar) {
            sidebar.poke.notify_one();
        }
        true
    }

    fn resolve_topic(&self, topic: &TopicId) -> Option<TopicId> {
        let registered = self
            .registered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match topic {
            TopicId::Panel(path) => {
                let id = registered.iter().find_map(|(id, registered_path)| {
                    (path_key(registered_path) == path_key(path)).then_some(id.clone())
                })?;
                Some(TopicId::PanelSection {
                    worktree: id,
                    section: PanelSection::Git,
                })
            }
            TopicId::PanelSection { worktree, section } if registered.contains_key(worktree) => {
                Some(TopicId::PanelSection {
                    worktree: worktree.clone(),
                    section: *section,
                })
            }
            TopicId::PanelSection { .. } => None,
            other => Some(other.canonical()),
        }
    }

    fn resolve_topics(&self, topic: &TopicId) -> Option<Vec<TopicId>> {
        if let TopicId::Panel(path) = topic {
            let registered = self
                .registered
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let id = registered.iter().find_map(|(id, registered_path)| {
                (path_key(registered_path) == path_key(path)).then_some(id.clone())
            })?;
            return Some(panel_section_topics(id));
        }
        self.resolve_topic(topic).map(|topic| vec![topic])
    }

    fn worktree_path(&self, topic: &TopicId) -> Option<String> {
        let id = topic.worktree()?;
        self.registered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    fn set_registered(&self, worktrees: &[thegn_svc::control::WorktreeInfo]) {
        let next: std::collections::HashMap<String, String> = worktrees
            .iter()
            .map(|wt| (wt.id.clone(), wt.path.clone()))
            .collect();
        self.set_registered_map(next);
    }

    fn set_registered_map(&self, next: HashMap<String, String>) {
        let removed = {
            let mut registered = self
                .registered
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = registered
                .keys()
                .filter(|id| !next.contains_key(*id))
                .cloned()
                .collect::<std::collections::HashSet<_>>();
            *registered = next;
            removed
        };
        {
            let topics = self.lock();
            self.refresh_watch(&topics);
        }
        if removed.is_empty() {
            return;
        }
        for worktree in &removed {
            for section in [
                PanelSection::Git,
                PanelSection::Pr,
                PanelSection::Review,
                PanelSection::Ci,
            ] {
                self.snapshots.remove(&TopicId::PanelSection {
                    worktree: worktree.clone(),
                    section,
                });
            }
        }
        let mut topics = self.lock();
        let ended = topics
            .keys()
            .filter(|topic| {
                matches!(topic, TopicId::PanelSection { worktree, .. } if removed.contains(worktree))
            })
            .cloned()
            .collect::<Vec<_>>();
        for topic in ended {
            if let Some(state) = topics.get(&topic) {
                for sub in &state.subs {
                    sub.shared.offer_gone(&topic, state.incarnation);
                }
            }
            self.end_topic(&mut topics, &topic);
        }
    }

    fn defer_panel_resolution(
        self: &Arc<Self>,
        conn: u64,
        shared: &Arc<ConnShared>,
        topic: &TopicId,
    ) {
        self.pending_panels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(PendingPanel {
                conn,
                shared: shared.clone(),
                topic: topic.clone(),
            });
        if self.roster_refresh.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = self.clone();
        drop(tokio::spawn(async move {
            let built = tokio::time::timeout(
                Duration::from_secs(2),
                inner.paced_build(&TopicId::Worktrees, Caller::Get),
            )
            .await;
            if let Ok(Paced {
                built: Built::Body(body),
                ..
            }) = built
                && let Ok(roster) = serde_json::from_str::<WorktreesView>(&body)
            {
                let paths = roster
                    .worktrees
                    .iter()
                    .map(|worktree| (worktree.id.clone(), worktree.path.clone()))
                    .collect::<Vec<_>>();
                inner.set_registered_map(paths.into_iter().collect());
            }
            let pending = std::mem::take(
                &mut *inner
                    .pending_panels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            );
            for item in pending {
                let Some(resolved) = inner.resolve_topics(&item.topic) else {
                    item.shared.refuse(&item.topic, REFUSALS_WAITING);
                    continue;
                };
                for topic in resolved {
                    match item.shared.reserve(&topic, MAX_TOPICS_PER_CONNECTION) {
                        Reserve::New | Reserve::Held => {
                            inner.add_sub(item.conn, &item.shared, &topic);
                        }
                        Reserve::Full => {
                            item.shared.refuse(&item.topic, REFUSALS_WAITING);
                        }
                    }
                }
            }
            inner.roster_refresh.store(false, Ordering::Release);
            let raced = std::mem::take(
                &mut *inner
                    .pending_panels
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            );
            for item in raced {
                inner.defer_panel_resolution(item.conn, &item.shared, &item.topic);
            }
        }));
    }
}

fn path_key(path: &str) -> String {
    match TopicId::Panel(path.to_owned()).canonical() {
        TopicId::Panel(path) => path,
        _ => path.to_owned(),
    }
}

/// The long-lived work of one subscribed topic: build, publish, then wait for
/// a poke and a paced deadline, and repeat. Ends when the topic does.
async fn topic_task(
    hub: Arc<HubInner>,
    topic: TopicId,
    spec: &'static TopicSpec,
    poke: Arc<Notify>,
) {
    let epoch = Instant::now();
    let now = || millis(epoch.elapsed());
    let mut feed = spec.feed.map(|_| hub.events.subscribe());
    let mut pacer = Pacer::default();
    let mut caller = Caller::Initial;
    let mut provider_failures = 0u32;
    loop {
        pacer.build_started(now());
        let Paced { built, from_cache } = hub.paced_build(&topic, caller).await;
        let provider_failed = match &built {
            Built::Failed => true,
            Built::Body(body) => {
                serde_json::from_str::<serde_json::Value>(body).is_ok_and(|value| {
                    value
                        .get("state")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|state| state == "unavailable")
                })
            }
            Built::Gone => false,
        };
        if matches!(
            topic,
            TopicId::PanelSection {
                section: PanelSection::Pr | PanelSection::Review | PanelSection::Ci,
                ..
            }
        ) {
            provider_failures = if provider_failed {
                provider_failures.saturating_add(1)
            } else {
                0
            };
        }
        caller = Caller::Rebuild;
        if !hub.publish(&topic, built) {
            return;
        }
        if from_cache {
            // Answered from a build that is still inside its floor: schedule
            // the real rebuild, which waits the floor out.
            pacer.poke(now());
        }
        // The topic's own clock, if it has one: a single sleep armed after each
        // build, never a repeating timer.
        let mut refresh_at = hub
            .builder
            .get()
            .and_then(|builder| builder.next_refresh(&topic))
            .map(|base| panel_retry_delay(&topic, base, provider_failures))
            .map(|after| now() + millis(after));
        loop {
            let deadline = pacer.deadline(&spec.pacing);
            let refresh = refresh_at;
            let mut feed_closed = false;
            tokio::select! {
                () = sleep_until_ms(epoch, refresh), if refresh.is_some() => {
                    refresh_at = None;
                    pacer.poke(now());
                }
                () = poke.notified() => pacer.poke(now()),
                received = recv_feed(&mut feed) => match received {
                    Ok(frame) => {
                        if spec.feed.is_some_and(|wants| wants(&frame)) {
                            pacer.poke(now());
                        }
                    }
                    // Frames were lost; the topic may have changed.
                    Err(broadcast::error::RecvError::Lagged(_)) => pacer.poke(now()),
                    Err(broadcast::error::RecvError::Closed) => feed_closed = true,
                },
                () = sleep_until_ms(epoch, deadline), if deadline.is_some() => break,
            }
            if feed_closed {
                feed = None;
            }
        }
    }
}

/// Back off panel provider retries exponentially after an unavailable or
/// failed build, capped at five minutes. A successful read resets the streak.
fn panel_retry_delay(topic: &TopicId, base: Duration, failures: u32) -> Duration {
    if !matches!(
        topic,
        TopicId::PanelSection {
            section: PanelSection::Pr | PanelSection::Review | PanelSection::Ci,
            ..
        }
    ) {
        return base;
    }
    let multiplier = 1u32.checked_shl(failures.min(4)).unwrap_or(u32::MAX);
    base.saturating_mul(multiplier)
        .min(Duration::from_secs(300))
}

async fn recv_feed(
    feed: &mut Option<broadcast::Receiver<Arc<EventFrame>>>,
) -> Result<Arc<EventFrame>, broadcast::error::RecvError> {
    match feed {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_ms(epoch: Instant, at_ms: Option<u64>) {
    if let Some(ms) = at_ms {
        tokio::time::sleep_until(epoch + Duration::from_millis(ms)).await;
    }
}

// --- a subscription's control handle --------------------------------------------------------

/// One subscription's topic set. Dropping it releases every topic.
struct Conn {
    hub: Arc<HubInner>,
    id: u64,
    shared: Arc<ConnShared>,
    /// The frame queue's sender, moved into the pump when the first topic is
    /// subscribed: a subscription that holds nothing runs nothing.
    frames: Mutex<Option<mpsc::Sender<EventFrame>>>,
}

impl Conn {
    fn start_pump(&self) {
        let tx = self.frames.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(tx) = tx {
            spawn_pump(self.shared.clone(), tx, self.hub.pumps.clone());
        }
    }
}

impl ViewControl for Conn {
    fn subscribe(&self, topics: &[TopicId]) {
        self.start_pump();
        for topic in topics {
            if spec_for(topic).is_none() {
                self.shared.refuse(topic, REFUSALS_WAITING);
                continue;
            }
            let Some(resolved) = self.hub.resolve_topics(topic) else {
                if matches!(topic, TopicId::Panel(_) | TopicId::PanelSection { .. }) {
                    self.hub
                        .defer_panel_resolution(self.id, &self.shared, topic);
                    continue;
                }
                self.shared.refuse(topic, REFUSALS_WAITING);
                continue;
            };
            for resolved in resolved {
                match self.shared.reserve(&resolved, MAX_TOPICS_PER_CONNECTION) {
                    Reserve::New | Reserve::Held => {
                        self.hub.add_sub(self.id, &self.shared, &resolved)
                    }
                    Reserve::Full => {
                        tracing::debug!(target: "thegn::views", %topic, "topic refused: subscription is full");
                        self.shared.refuse(topic, REFUSALS_WAITING);
                        break;
                    }
                }
            }
        }
    }

    fn unsubscribe(&self, topics: &[TopicId]) {
        for topic in topics {
            let resolved = self
                .hub
                .resolve_topics(topic)
                .unwrap_or_else(|| match topic {
                    TopicId::Panel(path) => panel_section_topics(worktree_id(&path_key(path))),
                    _ => vec![topic.clone()],
                });
            for resolved in resolved {
                if self.shared.release(&resolved) {
                    self.hub.remove_sub(self.id, &resolved);
                }
            }
        }
    }

    fn refresh(&self, topics: &[TopicId]) {
        for topic in topics {
            let Some(topics) = self.hub.resolve_topics(topic) else {
                continue;
            };
            for topic in topics {
                if self.shared.holds(&topic) && spec_for(&topic).is_some_and(refreshable) {
                    self.hub.poke_held(&topic);
                }
            }
        }
    }
}

/// Whether a client's re-subscribe asks this topic for a fresh build: every
/// time-driven topic (its source moves with time or an external provider), and
/// the database-backed topics, whose only other invalidation is a write.
fn refreshable(spec: &TopicSpec) -> bool {
    spec.time_driven || matches!(spec.kind, "pipeline" | "shares")
}

/// What a legacy `panel:<path>` subscription resolves to: the three sections
/// that predate the review topic. `panel:<id>:review` is a paced forge
/// conversation fetch, so it is subscribed only by a client that names it.
fn panel_section_topics(id: String) -> Vec<TopicId> {
    [PanelSection::Git, PanelSection::Pr, PanelSection::Ci]
        .into_iter()
        .map(|section| TopicId::PanelSection {
            worktree: id.clone(),
            section,
        })
        .collect()
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.shared.close();
        for topic in self.shared.held_topics() {
            self.shared.release(&topic);
            self.hub.remove_sub(self.id, &topic);
        }
    }
}

impl HubInner {
    fn poke_held(&self, topic: &TopicId) {
        if let Some(state) = self.lock().get(topic) {
            state.poke.notify_one();
        }
    }
}

/// `Hello.features` the daemon advertises: the view stream, and that an
/// observer attach is read-only (its input and resizes are refused with a JSON
/// text frame and never reach the PTY).
pub(crate) fn features() -> Vec<String> {
    vec![
        FEATURE_VIEWS_V1.to_owned(),
        thegn_core::view::FEATURE_SIDEBAR_V1.to_owned(),
        thegn_core::view::FEATURE_REVIEW_V1.to_owned(),
        thegn_core::view::FEATURE_NOTIFICATIONS_V1.to_owned(),
        FEATURE_CALENDAR_V1.to_owned(),
        thegn_core::view::FEATURE_PIPELINE_V1.to_owned(),
        thegn_core::view::FEATURE_SHARES_V1.to_owned(),
        thegn_core::view::FEATURE_CONTAINERS_V1.to_owned(),
        thegn_core::view::FEATURE_PLUGINS_V1.to_owned(),
        thegn_core::features::FEATURE_OBSERVER_READONLY.to_owned(),
        thegn_core::features::FEATURE_INPUT_ACK_V1.to_owned(),
        thegn_core::features::FEATURE_IDEMPOTENCY_V1.to_owned(),
    ]
}

// --- the daemon's builder ------------------------------------------------------------------

/// Builds each topic from the daemon's own `ControlApi` reads, so a view is
/// exactly what the corresponding list endpoints answer.
pub(crate) struct ServiceBuilder(pub Weak<DaemonService>);

pub(crate) fn fitted<T: thegn_core::view::ViewBody>(view: T) -> Built {
    match String::from_utf8(encode_fitting(view)) {
        Ok(body) => Built::Body(body),
        Err(_) => Built::Failed,
    }
}

fn fitted_section<T: serde::Serialize>(section: Section<T>) -> Built {
    match serde_json::to_string(&section) {
        Ok(body) if body.len() <= thegn_core::view::MAX_VIEW_BODY => Built::Body(body),
        Ok(_) => Built::Body(thegn_core::view::TRUNCATED_BODY.to_owned()),
        Err(_) => Built::Failed,
    }
}

/// Stable panel identity shared by the service and its topic tests. The path
/// is the registered spelling; ids are opaque and deliberately disclose no
/// path material.
pub(crate) fn worktree_id(path: &str) -> String {
    let digest = thegn_core::identity::digest_parts(
        "thegn-view-worktree",
        &[thegn_core::identity::BytePart::new(path.as_bytes())],
    )
    .expect("registered worktree paths fit the bounded identity encoding");
    let mut id = String::from("wt_");
    for byte in &digest[..8] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

impl TopicBuilder for ServiceBuilder {
    fn seed_roster(&self) -> Option<BoxFuture<'static, Option<Roster>>> {
        let svc = self.0.upgrade()?;
        Some(Box::pin(async move {
            match svc
                .with_db(thegn_core::store::WorkspaceStore::worktrees)
                .await
            {
                Ok(rows) => Some(
                    rows.into_iter()
                        .map(|row| (worktree_id(&row.worktree), row.worktree))
                        .collect(),
                ),
                Err(error) => {
                    tracing::debug!(target: "thegn::views", %error, "worktree roster read failed; the registry is unchanged");
                    None
                }
            }
        }))
    }

    fn build<'a>(&'a self, topic: &'a TopicId) -> BoxFuture<'a, Built> {
        Box::pin(async move {
            let Some(svc) = self.0.upgrade() else {
                return Built::Gone;
            };
            match topic {
                TopicId::Sessions => match svc.list_sessions().await {
                    Ok(sessions) => fitted(SessionsView {
                        sessions,
                        truncated: false,
                    }),
                    Err(error) => build_failed(topic, &error),
                },
                TopicId::Worktrees => match svc.list_worktrees().await {
                    Ok(mut worktrees) => {
                        for wt in &mut worktrees {
                            wt.id = worktree_id(&wt.path);
                        }
                        svc.views.inner.set_registered(&worktrees);
                        // The config projection is scoped to registered
                        // worktrees; refresh it when that context set changes.
                        svc.views.poke(&TopicId::Config);
                        fitted(WorktreesView {
                            worktrees,
                            truncated: false,
                        })
                    }
                    Err(error) => build_failed(topic, &error),
                },
                TopicId::Status => {
                    let session_count = svc.sessions.lock().await.len();
                    fitted(StatusView {
                        daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
                        daemon_id: svc.daemon_id.clone(),
                        session_count: u32::try_from(session_count).unwrap_or(u32::MAX),
                        accepting: svc.accepting.load(Ordering::Acquire),
                        proto: thegn_core::control_wire::PROTO_VERSION,
                        features: features(),
                        maintenance: crate::maintenance_status::snapshot(),
                        truncated: false,
                    })
                }
                TopicId::Config => {
                    super::view_config::ensure_watching(&svc);
                    let (config, generation) = super::view_config::current_with_generation(&svc);
                    let user_themes = super::view_config::user_themes(&config).await;
                    let worktrees = svc
                        .with_db(thegn_core::store::WorkspaceStore::worktrees)
                        .await
                        .unwrap_or_default();
                    let contexts: Vec<_> = worktrees
                        .iter()
                        .filter(|row| !row.repo_root.is_empty())
                        .map(|row| {
                            let root = std::path::PathBuf::from(&row.repo_root);
                            (
                                worktree_id(&row.worktree),
                                root.clone(),
                                thegn_core::config::workspace_slug(&root),
                            )
                        })
                        .collect();
                    fitted(super::view_config::config_projection(
                        &config,
                        &contexts,
                        &user_themes,
                        generation,
                    ))
                }
                TopicId::Weather => {
                    super::view_config::ensure_watching(&svc);
                    super::view_weather::build(&svc).await
                }
                TopicId::Metrics => {
                    super::view_config::ensure_watching(&svc);
                    super::view_metrics::build(&svc).await
                }
                TopicId::Usage => {
                    super::view_config::ensure_watching(&svc);
                    super::view_usage::build(&svc).await
                }
                TopicId::Notifications => super::view_notifications::build(&svc).await,
                TopicId::Calendar { year, month } => {
                    super::view_calendar::build(&svc, *year, *month).await
                }
                TopicId::Pipeline => {
                    super::view_db_watch::ensure_watching(&svc).await;
                    super::view_pipeline::build(&svc).await
                }
                TopicId::Shares => {
                    super::view_db_watch::ensure_watching(&svc).await;
                    super::view_shares::build(&svc).await
                }
                TopicId::Containers => super::view_containers::build(&svc).await,
                TopicId::Lead => {
                    let cfg = super::view_config::current(&svc);
                    let now_ms = thegn_core::util::now_ms();
                    let now_secs = now_ms / 1000;
                    let ttl_secs = cfg.lead.as_ref().map_or(0, |lead| lead.token_ttl_secs);
                    let limits = thegn_core::automation_budget::Budgets::from_config(
                        &cfg.effective_automations(),
                    );
                    let approval_ttl_secs = cfg.pipeline.supervisor.approval_ttl_secs;
                    let fetched = svc
                        .with_db(move |db| {
                            let paused = thegn_core::automation_control::paused_strict(db)
                                .map_err(|error| format!("{error:#}"));
                            let usage = db
                                .automation_budget_usage(now_ms)
                                .map_err(|error| format!("{error:#}"));
                            let pending = super::lead_caps::approvals::pending_with_ttl(
                                db,
                                now_ms,
                                approval_ttl_secs,
                                99,
                                None,
                            )
                            .map_err(|error| format!("{error:#}"));
                            let runs = db
                                .lead_automation_runs(20, now_secs)
                                .map_err(|error| format!("{error:#}"));
                            let events = db.lead_events(0, 1).map_err(|error| format!("{error:#}"));
                            Ok((paused, usage, pending, runs, events))
                        })
                        .await;
                    let (paused, usage, pending, runs, events) = match fetched {
                        Ok(facts) => facts,
                        Err(error) => {
                            let error = format!("{error}");
                            (
                                Err(error.clone()),
                                Err(error.clone()),
                                Err(error.clone()),
                                Err(error.clone()),
                                Err(error),
                            )
                        }
                    };
                    let tab_sessions = svc
                        .sessions
                        .lock()
                        .await
                        .values()
                        .filter(|entry| entry.lead_opener.is_some())
                        .count()
                        .min(u32::MAX as usize) as u32;
                    let run_bound_secs = (cfg
                        .effective_automations()
                        .action_timeout_secs
                        .min(i64::MAX as u64) as i64)
                        .saturating_add(thegn_core::lead_bar::HEADLESS_GRACE_SECS);
                    let headless_running = runs.as_ref().is_ok_and(|rows| {
                        thegn_core::lead_bar::in_flight_until(rows, run_bound_secs, now_secs)
                            .is_some_and(|until| until > now_secs)
                    });
                    fitted(thegn_core::lead_bar::status_view(
                        thegn_core::lead_bar::LeadFacts {
                            configured: crate::lead::enabled(&cfg),
                            login: cfg.lead.as_ref().is_some_and(|lead| lead.account.is_some()),
                            listener: crate::lead::enabled(&cfg),
                            paused,
                            limits,
                            automation_lanes: usage
                                .as_ref()
                                .map(|usage| usage.active_lanes)
                                .map_err(|error| error.clone()),
                            usage,
                            pending,
                            runs,
                            events,
                            tab_sessions,
                            headless_running,
                            run_bound_secs,
                            token_ttl_secs: ttl_secs,
                            now_secs,
                        },
                    ))
                }
                TopicId::Plugins => super::view_plugins::build(&svc).await,
                TopicId::Panel(path) => build_panel(&svc, path, PanelSection::Git).await,
                TopicId::PanelSection { section, .. } => {
                    let Some(path) = svc.views.inner.worktree_path(topic) else {
                        return Built::Gone;
                    };
                    build_panel(&svc, &path, *section).await
                }
                TopicId::Sidebar => build_sidebar(&svc).await,
                TopicId::Unknown(_) => Built::Gone,
            }
        })
    }

    fn next_refresh(&self, topic: &TopicId) -> Option<Duration> {
        let svc = self.0.upgrade()?;
        match topic {
            TopicId::Weather => {
                super::view_weather::next_refresh(&super::view_config::current(&svc).weather)
            }
            TopicId::Metrics => {
                super::view_metrics::next_refresh(&super::view_config::current(&svc).metrics)
            }
            TopicId::Usage => super::view_usage::next_refresh(&super::view_config::current(&svc)),
            TopicId::Notifications | TopicId::Config => None,
            TopicId::Calendar { .. } => Some(Duration::from_secs(60)),
            TopicId::Lead => Some(Duration::from_secs(15)),
            // Pipeline and shares have no clock: they are poked by writes
            // (`view_db_watch`), never by a timer.
            TopicId::Pipeline | TopicId::Shares => None,
            TopicId::Containers => Some(super::view_containers::REFRESH),
            TopicId::Plugins => Some(super::view_plugins::LIVENESS_REFRESH),
            TopicId::PanelSection {
                section: PanelSection::Pr,
                ..
            } => Some(Duration::from_secs(15)),
            TopicId::PanelSection {
                section: PanelSection::Ci,
                ..
            } => Some(Duration::from_secs(30)),
            TopicId::PanelSection {
                section: PanelSection::Review,
                ..
            } => Some(super::view_review::REFRESH),
            _ => None,
        }
    }
}

async fn build_sidebar(svc: &Arc<DaemonService>) -> Built {
    use thegn_core::store::{CacheStore, WorkspaceStore};
    let rows = match svc.with_db(|db| db.worktrees()).await {
        Ok(rows) => rows,
        Err(error) => return build_failed(&TopicId::Sidebar, &error),
    };
    let roster = rows
        .iter()
        .map(|row| (worktree_id(&row.worktree), row.worktree.clone()))
        .collect::<Vec<_>>();
    // Remote and suspended worktrees have no local `.git` to watch.
    svc.views.set_remote_worktrees(
        rows.iter()
            .filter(|row| {
                thegn_core::remote::GitLoc::from_db(&row.worktree, Some(&row.location)).is_remote()
            })
            .map(|row| row.worktree.clone())
            .collect(),
    );
    svc.views.register_paths(&roster);
    // Match the TUI's workspace registry source: the persisted display name
    // and kind, rather than inferring them from a path basename.
    let workspace_labels = match svc.with_db(|db| db.workspaces()).await {
        Ok(workspaces) => workspaces
            .into_iter()
            .map(|workspace| (workspace.repo_path, (workspace.name, workspace.kind)))
            .collect::<HashMap<_, _>>(),
        Err(error) => return build_failed(&TopicId::Sidebar, &error),
    };
    // Git is read only for the worktrees whose cached facts are missing; a
    // panel/git event or a roster change drops a worktree's entry.
    let mut git_facts: HashMap<String, GlyphFacts> = HashMap::with_capacity(rows.len());
    let mut missing = Vec::new();
    for row in &rows {
        match svc.views.glyph_facts(&row.worktree) {
            Some(facts) => {
                git_facts.insert(row.worktree.clone(), facts);
            }
            None => missing.push(row.clone()),
        }
    }
    svc.views
        .store_glyph_facts([], rows.iter().map(|row| row.worktree.as_str()));
    let focused_paths = svc.views.focused_worktrees();
    let focused_roots = rows
        .iter()
        .filter(|row| focused_paths.contains(&row.worktree))
        .map(|row| row.repo_root.clone())
        .collect::<std::collections::HashSet<_>>();
    let session_paths = svc
        .sessions
        .lock()
        .await
        .values()
        .filter_map(|entry| entry.meta.worktree.clone())
        .collect::<std::collections::HashSet<_>>();
    let claimed = missing
        .into_iter()
        .filter(|row| svc.views.claim_glyph_read(&row.worktree))
        .collect::<Vec<_>>();
    let claimed = glyph_read_order(claimed, &focused_roots, &session_paths);
    if !claimed.is_empty() {
        // best-effort: detached glyph reads cache results and poke the sidebar as they land.
        let _reader = tokio::spawn(read_glyphs_in_background(
            svc.views.clone(),
            crate::git_handle::get(),
            claimed
                .into_iter()
                .map(|row| {
                    let generation = svc.views.glyph_generation(&row.worktree);
                    (row, generation)
                })
                .collect(),
            GLYPH_READ_WORKERS,
        ));
    }
    let rows_for_observation = rows.clone();
    let branch_observations = match tokio::task::spawn_blocking(move || {
        crate::worktree_snapshot::observe_rows(
            &*crate::git_handle::get(),
            &rows_for_observation,
            crate::worktree_snapshot::RemoteRead::BridgedOnly,
        )
    })
    .await
    {
        Ok(observations) => observations,
        Err(error) => {
            return build_failed(
                &TopicId::Sidebar,
                &ControlError::Internal(anyhow::anyhow!("sidebar branch task: {error}")),
            );
        }
    };
    let pr_rows = match svc.pr_status().await {
        Ok(reply) => reply.prs,
        Err(error) => return build_failed(&TopicId::Sidebar, &error),
    };
    let cache_paths: Vec<String> = rows.iter().map(|row| row.worktree.clone()).collect();
    let ci_cache = match svc
        .with_db(move |db| {
            cache_paths
                .into_iter()
                .map(|path| {
                    db.get_ci_cache_entry(&path)
                        .map(|entry| (path, entry.map(|(json, _, _)| json)))
                })
                .collect::<anyhow::Result<HashMap<_, _>>>()
        })
        .await
    {
        Ok(cache) => cache,
        Err(error) => return build_failed(&TopicId::Sidebar, &error),
    };
    let mut rows = rows;
    rows.sort_by(|a, b| {
        (a.repo_root.as_str(), a.position, a.worktree.as_str()).cmp(&(
            b.repo_root.as_str(),
            b.position,
            b.worktree.as_str(),
        ))
    });
    let repo_roots: std::collections::BTreeSet<String> =
        rows.iter().map(|row| row.repo_root.clone()).collect();
    let workspaces = sidebar_workspaces(&repo_roots, &workspace_labels);
    let folders = match svc
        .with_db(move |db| {
            let mut folders = Vec::new();
            for root in repo_roots {
                folders.extend(db.folders_for_workspace(&root)?);
            }
            Ok(folders)
        })
        .await
    {
        Ok(folders) => folders,
        Err(error) => return build_failed(&TopicId::Sidebar, &error),
    };
    let templates = svc
        .config
        .worktree_templates
        .iter()
        .map(|template| template.name.clone())
        .collect();
    let mut worktrees = Vec::with_capacity(rows.len());
    let mut external_roots = HashMap::new();
    for row in rows {
        let id = worktree_id(&row.worktree);
        let (dirty, ahead, behind) = git_facts.get(&row.worktree).copied().unwrap_or_default();
        let pr = pr_rows
            .iter()
            .find(|pr| pr.worktree == row.worktree)
            .map(|pr| SidebarPrView {
                number: pr.number,
                state: pr.state.clone(),
            });
        let ci = ci_cache
            .get(&row.worktree)
            .and_then(Option::as_ref)
            .and_then(|json| {
                // best-effort: malformed cached provider JSON is a missing badge; the next provider refresh can replace it.
                let runs = match serde_json::from_str::<Vec<thegn_core::view::CiRunView>>(json) {
                    Ok(runs) => runs,
                    Err(_) => return None,
                };
                runs.first().map(|run| {
                    match run.state {
                        thegn_core::view::CiRunState::Fail => "fail",
                        thegn_core::view::CiRunState::Running => "running",
                        thegn_core::view::CiRunState::Pending => "pending",
                        thegn_core::view::CiRunState::Pass => "pass",
                        thegn_core::view::CiRunState::Cancelled => "cancelled",
                        thegn_core::view::CiRunState::Skipped => "skipped",
                        thegn_core::view::CiRunState::Unknown => "unknown",
                    }
                    .to_owned()
                })
            });
        let env_degraded = row.location.is_empty()
            && row.env_name.as_deref().is_some_and(|env| {
                !env.is_empty()
                    && env != "default"
                    && match svc.config.env.get(env) {
                        Some(config) => matches!(
                            config.placement,
                            thegn_core::config::PlacementMode::Provider
                        ),
                        None => true,
                    }
            });
        let external = row.location.is_empty()
            && crate::hydrate::row_is_external(
                &row.repo_root,
                &row.worktree,
                row.folder_id,
                &svc.config,
                &mut external_roots,
            );
        worktrees.push(SidebarWorktreeView {
            id,
            path: row.worktree.clone(),
            workspace: workspace_index(&workspaces, &row.repo_root),
            workspace_slug: row
                .tab_name
                .split_once('/')
                .map(|(slug, _)| slug)
                .unwrap_or_default()
                .to_owned(),
            // Carried once per workspace by `workspaces`.
            workspace_name: String::new(),
            workspace_kind: String::new(),
            tab_name: row.tab_name.clone(),
            repo_root: row.repo_root.clone(),
            branch: branch_observations
                .get(&row.worktree)
                .and_then(|observation| observation.display_branch(&row.branch))
                .unwrap_or("")
                .to_owned(),
            location: row.location.clone(),
            env_name: row.env_name.clone(),
            // The sidebar displays what the last launch actually entered,
            // not the sandbox backend the user selected.
            sandbox_backend: row.observed_backend.clone(),
            sandbox_profile: row.sandbox_profile.clone(),
            env_degraded,
            external,
            dirty,
            ahead,
            behind,
            git_pending: !git_facts.contains_key(&row.worktree),
            pr,
            ci,
            tier: None,
            pinned: None,
            folder: row.folder_id.and_then(|id| {
                folders
                    .iter()
                    .find(|folder| folder.folder_id == id)
                    .map(|folder| folder.name.clone())
            }),
        });
    }
    let folders = folders
        .into_iter()
        .map(|folder| SidebarFolderView {
            repo_root: folder.repo_path,
            name: folder.name,
            folder_id: folder.folder_id,
            position: folder.position,
        })
        .collect();
    fitted(SidebarView {
        workspaces,
        worktrees,
        folders,
        templates,
        truncated: false,
    })
}

/// The sidebar's workspace table, sorted by root. A root with no registry row
/// is labelled by its path.
fn sidebar_workspaces(
    repo_roots: &std::collections::BTreeSet<String>,
    labels: &HashMap<String, (String, String)>,
) -> Vec<SidebarWorkspaceView> {
    repo_roots
        .iter()
        .map(|root| {
            let (name, kind) = labels
                .get(root)
                .cloned()
                .unwrap_or_else(|| (root.clone(), "repo".into()));
            SidebarWorkspaceView {
                repo_root: root.clone(),
                name,
                kind,
            }
        })
        .collect()
}

/// Where `repo_root` sits in a table built by `sidebar_workspaces`, which keeps
/// it sorted by root.
fn workspace_index(workspaces: &[SidebarWorkspaceView], repo_root: &str) -> Option<u32> {
    let index = workspaces
        .binary_search_by(|workspace| workspace.repo_root.as_str().cmp(repo_root))
        .ok()?;
    u32::try_from(index).ok()
}

const GLYPH_READ_WORKERS: usize = 4;

fn glyph_read_order(
    mut rows: Vec<thegn_core::models::WorktreeRow>,
    focused_roots: &std::collections::HashSet<String>,
    session_paths: &std::collections::HashSet<String>,
) -> Vec<thegn_core::models::WorktreeRow> {
    // Subscribed panel roots are the active-workspace proxy; session worktrees follow.
    rows.sort_by_cached_key(|row| {
        let priority = if focused_roots.contains(&row.repo_root) {
            0
        } else if session_paths.contains(&row.worktree) {
            1
        } else {
            2
        };
        (
            priority,
            row.repo_root.clone(),
            row.position,
            row.worktree.clone(),
        )
    });
    rows
}

/// Read dirty/ahead/behind on a bounded set of blocking threads. Each result
/// is stored and published independently so the sidebar can fill in gradually.
pub(crate) async fn read_glyphs_in_background(
    hub: ViewHub,
    git: Arc<dyn thegn_svc::git::GitBackend>,
    queue: Vec<(thegn_core::models::WorktreeRow, u64)>,
    workers: usize,
) {
    use std::collections::VecDeque;
    let queue = Arc::new(Mutex::new(VecDeque::from(queue)));
    let count = workers.min(queue.lock().unwrap_or_else(|p| p.into_inner()).len());
    let mut handles = Vec::with_capacity(count);
    for _ in 0..count {
        let queue = queue.clone();
        let hub = hub.clone();
        let git = git.clone();
        handles.push(tokio::task::spawn_blocking(move || {
            loop {
                let next = queue.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
                let Some((row, generation)) = next else { break };
                let mut guard = GlyphReadGuard::new(hub.clone(), row.worktree.clone(), generation);
                let facts = read_one_glyph(&*git, &row);
                hub.finish_glyph_read(&row.worktree, generation, Some(facts));
                guard.disarm();
                hub.poke(&TopicId::Sidebar);
            }
        }));
    }
    for handle in handles {
        if let Err(error) = handle.await {
            tracing::warn!(target: "thegn::views", %error, "sidebar glyph worker failed");
        }
    }
}

struct GlyphReadGuard {
    hub: ViewHub,
    path: String,
    generation: u64,
    armed: bool,
}

impl GlyphReadGuard {
    fn new(hub: ViewHub, path: String, generation: u64) -> Self {
        Self {
            hub,
            path,
            generation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for GlyphReadGuard {
    fn drop(&mut self) {
        if self.armed {
            self.hub
                .finish_glyph_read(&self.path, self.generation, None);
        }
    }
}

fn read_one_glyph(
    git: &dyn thegn_svc::git::GitBackend,
    row: &thegn_core::models::WorktreeRow,
) -> GlyphFacts {
    let loc = thegn_core::remote::GitLoc::from_db(&row.worktree, Some(&row.location));
    if loc.is_remote() && thegn_svc::bridge::for_loc(&loc).is_none() {
        return (0, 0, 0);
    }
    let reads = git.glyph_reads(&loc);
    let dirty = reads.dirty.map(u32::from).unwrap_or(0);
    let (ahead, behind) = reads.ahead_behind.unwrap_or_default().unwrap_or((0, 0));
    (
        dirty,
        u32::try_from(ahead).unwrap_or(u32::MAX),
        u32::try_from(behind).unwrap_or(u32::MAX),
    )
}

fn build_failed(topic: &TopicId, error: &ControlError) -> Built {
    tracing::warn!(target: "thegn::views", %topic, %error, "view build failed");
    Built::Failed
}

/// Build exactly one panel section. CI is awaited in the topic task itself, so
/// unsubscribe cancellation owns and drops the provider request.
async fn build_panel(svc: &Arc<DaemonService>, path: &str, section: PanelSection) -> Built {
    if section == PanelSection::Review {
        return super::view_review::build(svc, path).await;
    }
    match section {
        PanelSection::Git => match svc.git_status(path).await {
            Ok(files) => fitted_section(Section::Ready(GitStatusView {
                files: files
                    .into_iter()
                    .map(|f| GitFileView {
                        path: f.path,
                        code: f.code,
                        blob: f.blob,
                    })
                    .collect(),
                truncated: false,
                index_tree: svc.git_index_tree(path).await,
            })),
            Err(ControlError::NotFound(_)) => Built::Gone,
            Err(error) => fitted_section(Section::<GitStatusView>::Unavailable {
                detail: error.to_string(),
            }),
        },
        PanelSection::Pr => match svc.pr_status().await {
            Ok(reply) => match reply
                .prs
                .into_iter()
                .find(|row| gate_key(&row.worktree) == gate_key(path))
            {
                Some(row) => fitted_section(Section::Ready(PrView {
                    number: row.number,
                    title: row.title,
                    branch: row.branch,
                    state: row.state,
                    url: row.url,
                    is_draft: row.is_draft,
                    fetched_at: row.fetched_at,
                })),
                None => fitted_section(Section::<PrView>::NotConfigured),
            },
            Err(error) => fitted_section(Section::<PrView>::Unavailable {
                detail: error.to_string(),
            }),
        },
        PanelSection::Ci => match svc.ci_runs(path, PANEL_CI_RUNS).await {
            Ok(reply) => fitted_section(ci_section(Ok(reply))),
            Err(ControlError::NotFound(_)) => Built::Gone,
            Err(error) => fitted_section(ci_section(Err(error))),
        },
        PanelSection::Review => Built::Failed,
    }
}

fn ci_section(result: Result<thegn_svc::control::CiRunsReply, ControlError>) -> Section<CiView> {
    match result {
        Ok(reply) => {
            let mut runs: Vec<CiRunView> = serde_json::from_value(reply.runs).unwrap_or_default();
            for run in &mut runs {
                run.can_rerun = (run.state != thegn_core::view::CiRunState::Running
                    && reply.caps.rerun_all)
                    || (run.state == thegn_core::view::CiRunState::Fail && reply.caps.rerun_failed)
                    || (matches!(
                        run.state,
                        thegn_core::view::CiRunState::Fail
                            | thegn_core::view::CiRunState::Cancelled
                    ) && reply.caps.rerun_failed_or_canceled);
                run.can_cancel = reply.caps.cancel
                    && matches!(
                        run.state,
                        thegn_core::view::CiRunState::Pending
                            | thegn_core::view::CiRunState::Running
                    );
                for job in &mut run.jobs {
                    job.can_rerun = match job.state {
                        thegn_core::view::CiRunState::Fail => {
                            reply.caps.rerun_failed || reply.caps.rerun_failed_or_canceled
                        }
                        thegn_core::view::CiRunState::Cancelled => {
                            reply.caps.rerun_failed_or_canceled
                        }
                        _ => reply.caps.rerun_all,
                    };
                    job.can_cancel = reply.caps.cancel
                        && matches!(
                            job.state,
                            thegn_core::view::CiRunState::Pending
                                | thegn_core::view::CiRunState::Running
                        );
                }
            }
            Section::Ready(CiView {
                runs,
                source: reply.source,
                fetched_at: reply.fetched_at,
                stale_reason: reply.stale_reason,
                truncated: false,
                caps: reply.caps,
            })
        }
        // No provider resolves for this worktree: nothing to configure here.
        Err(ControlError::FailedPrecondition(_) | ControlError::Unimplemented(_)) => {
            Section::NotConfigured
        }
        Err(error) => Section::Unavailable {
            detail: error.to_string(),
        },
    }
}

#[cfg(test)]
#[path = "views_refresh_tests.rs"]
mod refresh_tests;

#[cfg(test)]
mod tests;
