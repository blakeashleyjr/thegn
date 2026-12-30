//! The terminal UI's consumer of the service's view stream.
//!
//! This is the first place the TUI draws chrome from topics instead of from its
//! own hydration, and it fixes the pattern every later slice copies
//! (`docs/superpowers/specs/control-api.md`, "How the TUI consumes topics"):
//!
//! 1. **The handle.** [`ViewFeed`] obtains a [`ControlHandle`] with
//!    [`open_for_tui`] — the local daemon's socket when `[daemon] enabled`, the
//!    service hosted in this process otherwise — on a runtime task, never on the
//!    UI thread and never before the first frame. It connects only once some
//!    topic is wanted, so a configuration that draws none of these widgets opens
//!    no connection or daemon is started when neither the sidebar nor any
//!    configured service-backed widget is wanted.
//! 2. **The pump.** The stream's own pump wakes the loop through the
//!    [`Waker`](thegn_ui_core::Waker) the handle was built with — once per burst,
//!    only when a frame was queued (`ControlStream::try_next`). There is no
//!    polling task and no timer on this side: the loop still blocks with no
//!    timeout. On a wake the loop calls [`ViewFeed::drain`], which empties the
//!    stream into the [`ViewCache`] and reports which topics changed.
//! 3. **The damage.** [`channel`] maps a topic to the narrowest damage channel
//!    its widget needs (`bars` for the masthead/statusbar widgets), so a view
//!    delta never costs a chrome repaint. `render_plan`'s tests pin that those
//!    channels plan `Incremental`, not `Full`.
//! 4. **The cache.** The wire cache ([`ViewCache`]) lives here, owned by the
//!    loop. A widget's data is copied into the model by an `apply_*` function
//!    that returns whether anything changed, and an unchanged body repaints
//!    nothing (the service already publishes only on change; this is the second
//!    guard against a redelivered snapshot after a reconnect).
//!
//! **Seat versus workspace.** Topics carry *workspace* facts only: they come
//! from the service's configuration and state, and a remote TUI sees the
//! service's values. Seat facts (the local clock, battery, this machine's CPU
//! when the TUI is remote) stay client-side and are never topics; see the table
//! in `control-api.md`.
//!
//! **Config reload.** What a widget *draws* from a section (staleness
//! thresholds, which widgets exist) reloads in the client. What the service
//! *produces* (a weather location, a metrics target, the usage accounts)
//! reloads in the service: it watches its own configuration and re-points the
//! affected topics (`daemon::view_config`), for a daemon and for the hosted
//! service alike, so this side only has to resubscribe when the *set* of wanted
//! topics changes ([`ViewFeed::set_wanted`]).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::Duration;

use thegn_core::config::Config;
use thegn_core::view::{
    ContainersView, FEATURE_SIDEBAR_V1, FEATURE_VIEWS_V1, MetricHealthView, MetricsView,
    SessionsView, SidebarView, TopicId, UsageView, ViewCache, ViewCommand, ViewOutcome,
    WeatherView,
};
use thegn_core::weather::WeatherSnapshot;
use thegn_ui_core::Waker;

use crate::control_handle::{
    ControlHandle, ControlStream, Next, Skew, StreamCommand, StreamEnded, TransportKind,
    open_for_tui, remote_feature_refusal,
};

/// Connection attempts in one burst. With [`reconnect_delay`] this spans about
/// fifteen seconds; a daemon that cannot start in that time is reported, the
/// widgets stay as they were, and the next burst waits [`RETRY_INTERVAL`].
const MAX_CONNECT_ATTEMPTS: u32 = 5;
/// Wait before a feed that is not connected tries again on its own: after
/// exhausted attempts, a version-skew refusal, or a clean stream end.
// mechanism: reconnect pacing for a feed that heals itself; nothing to tune
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const VIEW_RECONNECTING_BANNER: &str = "views disconnected; reconnecting";
const VIEW_ENDED_BANNER: &str = "views disconnected by the service; retrying automatically";
const VIEW_REVOKED_BANNER: &str = "access revoked; re-pair, then restart thegn";
const VIEW_PROTOCOL_BANNER: &str = "views stopped: stream refused or invalid; restart thegn";
/// Cells the view banner keeps when it shares the status bar with a
/// configuration diagnostic, so an 80-column bar shows the start of both.
const SHARED_BANNER_COLS: usize = 44;
const VIEW_CONNECT_ERROR_PREFIX: &str = "views connection failed; retrying automatically: ";
const REQUIRED_VIEW_FEATURES: &[&str] = &[FEATURE_VIEWS_V1, FEATURE_SIDEBAR_V1];

/// The damage channel a topic's update needs. Maps onto
/// `thegn_ui_core::render_plan::Damage`: `Bars` is the masthead and statusbar
/// rects, `Statusbar` only the statusbar row, `Chrome` a full chrome recompose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Channel {
    Bars,
    /// Only the sidebar rect (the metrics section lives there).
    Sidebar,
    #[allow(dead_code)] // the plugin-segment topic (a later slice) is statusbar-only
    Statusbar,
    Chrome,
}

/// Whether `[model_proxy.budget]` alerts are on: they travel on the usage topic.
pub(crate) fn budget_alerts_on(cfg: &Config) -> bool {
    cfg.model_proxy.enabled && cfg.model_proxy.budget.enabled
}

/// The narrowest channel that repaints what `topic` draws. A topic with no
/// entry is `Chrome`: correct, if not cheap, until its slice says otherwise.
pub(crate) fn channel(topic: &TopicId) -> Channel {
    match topic {
        // Masthead and statusbar widgets, every one of them.
        TopicId::Weather => Channel::Bars,
        // The metrics section of the sidebar.
        TopicId::Metrics => Channel::Sidebar,
        TopicId::Sidebar | TopicId::Worktrees => Channel::Sidebar,
        // The daemon's session registry is shown by the status modal.
        TopicId::Sessions => Channel::Chrome,
        // The badge is a bars widget, but the usage panel section and the
        // overlay read the same data and no narrower channel covers the panel.
        // The topic changes once per poll interval, so the cost is nil.
        TopicId::Usage => Channel::Chrome,
        _ => Channel::Chrome,
    }
}

/// Sidebar and sessions topics feed required TUI surfaces; other topics are
/// subscribed only when the configuration draws their widgets. A topic that
/// is not wanted is never subscribed, so the service builds nothing for it.
pub(crate) fn wanted_topics(cfg: &Config) -> Vec<TopicId> {
    // Sidebar rows and the status modal's session roster are daemon-owned.
    // Sidebar interaction state (selection, scroll, filters, collapse marks
    // and pins) remains in the TUI.
    let mut wanted = vec![TopicId::Sidebar, TopicId::Worktrees, TopicId::Sessions];
    if crate::remote_mode::active() {
        // Names the server, which selects this client's own state directory.
        wanted.push(TopicId::Status);
    }
    if cfg.weather.is_active() {
        wanted.push(TopicId::Weather);
    }
    if !cfg.metrics.targets.is_empty() {
        wanted.push(TopicId::Metrics);
    }
    // The usage topic also carries the model-proxy budget alerts, which
    // the daemon builds only while the topic has a subscriber: keep it wanted
    // with usage tracking off when `[model_proxy.budget]` is on.
    if cfg.usage.enabled || budget_alerts_on(cfg) {
        wanted.push(TopicId::Usage);
    }
    if crate::lead::enabled(cfg) {
        wanted.push(TopicId::Lead);
    }
    wanted
}

/// Whether the TUI talks to a remote service: a `--connect` origin, else a
/// non-blank `THEGN_CONNECT` (the same precedence `open_for_tui` uses). A
/// remote TUI draws workspace facts from the service's topics; the System
/// tab labels the sections that still show this seat's own data.
pub(crate) fn is_remote_origin(connect_flag: Option<&str>, connect_env: Option<&str>) -> bool {
    connect_flag
        .into_iter()
        .chain(connect_env)
        .any(|origin| !origin.trim().is_empty())
}

/// The topics a feed subscribes: what the configuration draws, plus the
/// workspace topics a remote TUI needs so the System tab does not show this
/// machine's facts as the service host's. Locally the container ticker lists
/// this machine, which *is* the service host, so no topic is needed.
pub(crate) fn wanted_for(mut wanted: Vec<TopicId>, remote: bool) -> Vec<TopicId> {
    if remote && !wanted.contains(&TopicId::Containers) {
        wanted.push(TopicId::Containers);
    }
    wanted
}

/// What [`ViewFeed::apply_pending`] changed in the model, as the damage the loop
/// must raise. Each flag is the narrowest channel that repaints what changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Applied {
    pub bars: bool,
    pub sidebar: bool,
    pub statusbar: bool,
    pub chrome: bool,
    /// The weather reading changed: an open calendar popup carries the same
    /// reading and must be handed the model's field.
    pub weather: bool,
    /// A usage gather landed, whether or not its numbers moved. The alert state
    /// machine is driven by elapsed time (a standing alert's reminder), and an
    /// open usage overlay showing its loading shell is waiting on exactly this.
    pub usage_polled: bool,
    /// The usage numbers in the model changed.
    pub usage: bool,
    /// A session registry snapshot or delta landed for the open status modal.
    pub sessions: Option<crate::detail::DaemonSessions>,
    /// The daemon-owned tree inputs changed and the sidebar controller must
    /// rebuild rows from them before rendering.
    pub tree: bool,
}

/// Replace the modal's roster from the latest complete topic body. Session
/// view deltas carry complete replacement bodies, so the cache remains the
/// only place that folds revisions.
fn apply_sessions(slot: &mut crate::detail::DaemonSessions, view: Option<&SessionsView>) -> bool {
    let next = view.map_or(crate::detail::DaemonSessions::Unknown, |view| {
        crate::detail::DaemonSessions::Live(view.sessions.clone())
    });
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

impl Applied {
    fn raise(&mut self, channel: Channel) {
        match channel {
            Channel::Bars => self.bars = true,
            Channel::Sidebar => self.sidebar = true,
            Channel::Statusbar => self.statusbar = true,
            Channel::Chrome => self.chrome = true,
        }
    }
}

/// Wait before connection attempt `attempt + 1`: 0.5 s doubling to 30 s.
pub(crate) fn reconnect_delay(attempt: u32) -> Duration {
    Duration::from_millis(500u64.saturating_mul(1u64 << attempt.min(6)))
        .min(Duration::from_secs(30))
}

/// What one [`ViewFeed::drain`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Drained {
    /// Topics whose body changed (read them from the cache).
    pub updated: Vec<TopicId>,
}

/// A connection the connect task hands the loop.
struct Connected {
    /// Keeps a hosted service alive: the view builder holds the service weakly,
    /// so dropping the handle would end every topic. (It also owns the socket
    /// client for a daemon.)
    handle: ControlHandle,
    stream: ControlStream,
    skew: Skew,
}

enum Msg {
    Connected(Box<Connected>),
    Refused(String),
    GaveUp(String),
    /// The [`RetryTimer`] with this `seq` ran out.
    Retry(u64),
}

enum Link {
    /// Nothing is wanted: no connection exists.
    Idle,
    /// A connect task is running; its answer arrives on the inbox.
    Connecting,
    Live(Box<Live>),
    /// Not connected, with no connect task running: the attempts ran out, the
    /// service was refused for version skew, or the stream ended. A
    /// bounded-delay retry is armed while topics remain wanted, except after a
    /// protocol failure, which only a config reload tries again.
    GaveUp,
    /// The service revoked this process's credential. Final: the credential is
    /// resolved once per process, so neither a timer nor a config reload may
    /// connect with it again.
    Revoked,
}

struct Live {
    _service: ControlHandle,
    stream: ControlStream,
}

struct ShownBanner {
    text: String,
    /// The configuration diagnostic `text` was composed with.
    config: Option<String>,
}

/// A pending retry. Dropping it cancels the sleep, so a superseded or unwanted
/// retry never wakes the loop.
struct RetryTimer {
    /// Tells this timer's message from one an earlier timer had already queued.
    seq: u64,
    task: tokio::task::AbortHandle,
}

impl Drop for RetryTimer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The loop's end of the view stream. See the module docs.
pub(crate) struct ViewFeed {
    cfg: Arc<Config>,
    connect_flag: Option<String>,
    /// [`is_remote_origin`] for this feed, fixed at construction.
    remote: bool,
    waker: Arc<dyn Waker>,
    rt: tokio::runtime::Handle,
    link: Link,
    cache: ViewCache,
    wanted: Vec<TopicId>,
    /// Topics the live stream has been told to deliver.
    subscribed: HashSet<TopicId>,
    tx: Sender<Msg>,
    inbox: Receiver<Msg>,
    /// Why the widgets are not updating, for the status bar. Set whenever the
    /// feed loses or fails to get a connection, cleared by the next one.
    banner: Option<String>,
    /// What this feed last put in the model's banner.
    shown: Option<ShownBanner>,
    retry_interval: Duration,
    retry_seq: u64,
    /// The armed retry, if any. Set only while the link is [`Link::GaveUp`].
    retry: Option<RetryTimer>,
    degraded_logged: bool,
}

impl ViewFeed {
    /// A feed for `cfg`'s widgets. Connects (on `rt`) only if something is
    /// wanted. `waker` is the UI loop's; it must be pulsed by whatever delivers
    /// a frame or a connection.
    pub(crate) fn new(
        cfg: &Config,
        waker: Arc<dyn Waker>,
        rt: tokio::runtime::Handle,
        connect_flag: Option<String>,
    ) -> Self {
        let (tx, inbox) = std::sync::mpsc::channel();
        // Unset or not UTF-8 is no origin, the same as blank.
        let connect_env = std::env::var("THEGN_CONNECT").unwrap_or_default();
        let remote = is_remote_origin(connect_flag.as_deref(), Some(&connect_env));
        let mut feed = Self {
            cfg: Arc::new(cfg.clone()),
            connect_flag,
            remote,
            waker,
            rt,
            link: Link::Idle,
            cache: ViewCache::new(),
            wanted: Vec::new(),
            subscribed: HashSet::new(),
            tx,
            inbox,
            banner: None,
            shown: None,
            retry_interval: RETRY_INTERVAL,
            retry_seq: 0,
            retry: None,
            degraded_logged: false,
        };
        feed.set_wanted(wanted_topics(cfg));
        feed
    }

    /// Whether this feed talks to a remote service ([`is_remote_origin`]).
    pub(crate) fn is_remote(&self) -> bool {
        self.remote
    }

    /// The cache the `apply_*` functions read.
    #[cfg(test)]
    pub(crate) fn cache(&self) -> &ViewCache {
        &self.cache
    }

    /// Change what is wanted (a config reload). Starts the connection when the
    /// first topic is wanted, drops it when the last one goes, and otherwise
    /// subscribes or unsubscribes on the live stream at the next drain.
    pub(crate) fn set_wanted(&mut self, topics: Vec<TopicId>) {
        let topics = wanted_for(topics, self.remote);
        if self.wanted == topics && !matches!(self.link, Link::GaveUp) {
            return;
        }
        self.wanted = topics;
        match self.link {
            // No reload revives a revoked credential; only the banner follows
            // whether anything is wanted.
            Link::Revoked => {
                self.banner = (!self.wanted.is_empty()).then(|| VIEW_REVOKED_BANNER.into());
            }
            Link::Idle | Link::GaveUp if !self.wanted.is_empty() => self.connect(),
            _ if self.wanted.is_empty() => {
                // Nothing left to draw: release the service (and with it every
                // topic task and, in-process, the hosted service itself).
                self.link = Link::Idle;
                self.subscribed.clear();
                self.cache.clear();
                self.banner = None;
                self.retry = None;
            }
            _ => {}
        }
        // A live stream is brought in line at once; a connecting one when it
        // arrives. Failure to queue (a full command queue) retries at the next
        // drain, which every wake runs.
        self.sync_subscriptions();
    }

    /// Start a connect task. Exists only while disconnected.
    fn connect(&mut self) {
        self.retry = None;
        self.link = Link::Connecting;
        let cfg = self.cfg.clone();
        let connect_flag = self.connect_flag.clone();
        let waker = self.waker.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let mut last_error = None;
            for attempt in 0..MAX_CONNECT_ATTEMPTS {
                match connect_once(&cfg, waker.clone(), connect_flag.as_deref()).await {
                    Ok(ConnectResult::Ready(connected)) => {
                        send(&tx, &waker, Msg::Connected(Box::new(connected)));
                        return;
                    }
                    Ok(ConnectResult::Refused(message)) => {
                        send(&tx, &waker, Msg::Refused(message));
                        return;
                    }
                    Err(error) => {
                        tracing::debug!(target: "thegn::views", attempt, %error, "view stream connect failed");
                        last_error = Some(error);
                        tokio::time::sleep(reconnect_delay(attempt)).await;
                    }
                }
            }
            let error = last_error.unwrap_or_else(|| "unknown connection error".into());
            tracing::warn!(target: "thegn::views", %error, "the service did not answer; masthead and statusbar widgets keep what they show");
            send(&tx, &waker, Msg::GaveUp(error));
        });
    }

    /// Try again after [`RETRY_INTERVAL`], replacing any retry already armed.
    fn arm_retry(&mut self) {
        self.retry_seq += 1;
        let seq = self.retry_seq;
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        let interval = self.retry_interval;
        let task = self
            .rt
            .spawn(async move {
                tokio::time::sleep(interval).await;
                send(&tx, &waker, Msg::Retry(seq));
            })
            .abort_handle();
        self.retry = Some(RetryTimer { seq, task });
    }

    /// Bring the live stream's topic set in line with what is wanted.
    fn sync_subscriptions(&mut self) {
        let Link::Live(live) = &self.link else {
            return;
        };
        let control = live.stream.control();
        let add: Vec<TopicId> = self
            .wanted
            .iter()
            .filter(|topic| !self.subscribed.contains(*topic))
            .cloned()
            .collect();
        let remove: Vec<TopicId> = self
            .subscribed
            .iter()
            .filter(|topic| !self.wanted.contains(topic))
            .cloned()
            .collect();
        if !add.is_empty() {
            match control.try_send(StreamCommand::Views(ViewCommand::Subscribe {
                topics: add.clone(),
            })) {
                Ok(()) => self.subscribed.extend(add),
                Err(refused) => {
                    tracing::debug!(target: "thegn::views", ?refused, "subscribe not queued; retried at the next drain");
                }
            }
        }
        if !remove.is_empty() {
            match control.try_send(StreamCommand::Views(ViewCommand::Unsubscribe {
                topics: remove.clone(),
            })) {
                Ok(()) => {
                    for topic in &remove {
                        self.subscribed.remove(topic);
                    }
                }
                Err(refused) => {
                    tracing::debug!(target: "thegn::views", ?refused, "unsubscribe not queued; retried at the next drain");
                }
            }
        }
    }

    /// Empty the stream into the cache. Called by the loop after a wake; never
    /// blocks. Returns the topics whose body changed.
    pub(crate) fn drain(&mut self) -> Drained {
        let mut drained = Drained::default();
        self.take_connection();
        self.sync_subscriptions();
        let mut resubscribe: Vec<TopicId> = Vec::new();
        let mut ended = None;
        if let Link::Live(live) = &mut self.link {
            loop {
                match live.stream.try_next() {
                    Next::Frame(frame) => match self.cache.apply(&frame) {
                        ViewOutcome::Updated(topic) => {
                            if !drained.updated.contains(&topic) {
                                drained.updated.push(topic);
                            }
                        }
                        ViewOutcome::NeedsResubscribe(topic) | ViewOutcome::Malformed(topic) => {
                            resubscribe.push(topic);
                        }
                        // A topic the service ended (or refused): nothing more
                        // will arrive for it, and its widget keeps its last data.
                        ViewOutcome::Removed(_)
                        | ViewOutcome::MalformedHeld(_)
                        | ViewOutcome::Ignored => {}
                    },
                    Next::Empty => break,
                    Next::Ended(why) => {
                        ended = Some(why);
                        break;
                    }
                }
            }
            if !resubscribe.is_empty() {
                let topics = std::mem::take(&mut resubscribe);
                if let Err(refused) = live
                    .stream
                    .control()
                    .try_send(StreamCommand::Views(ViewCommand::Subscribe { topics }))
                {
                    tracing::debug!(target: "thegn::views", ?refused, "resubscribe not queued");
                }
            }
        }
        if let Some(why) = ended {
            self.on_ended(&why);
        }
        drained
    }

    /// The loop's one call: drain the stream, fold every updated topic into
    /// `model`, and say which damage to raise. Everything the loop does with the
    /// feed is this method, `set_wanted` and construction, so swapping the
    /// plumbing (a shared handle driver) touches no other call site.
    pub(crate) fn apply_pending(&mut self, model: &mut crate::chrome::FrameModel) -> Applied {
        let mut applied = Applied::default();
        let updated = self.drain().updated;
        if self.show_banner(&mut model.config_banner) {
            applied.raise(Channel::Statusbar);
        }
        if model.view_remote != self.remote {
            model.view_remote = self.remote;
            applied.raise(Channel::Chrome);
        }
        for topic in updated {
            match topic {
                TopicId::Status => {
                    if let Some(view) = self.cache.status().filter(|v| !v.daemon_id.is_empty()) {
                        crate::client_prefs::bind_remote(
                            crate::remote_mode::client_root(&view.daemon_id),
                            self.waker.clone(),
                        );
                    }
                }
                TopicId::Weather => {
                    if apply_weather(&mut model.weather, self.cache.weather()) {
                        applied.raise(channel(&topic));
                        applied.weather = true;
                    }
                }
                TopicId::Metrics => {
                    // Rows appearing or vanishing move the sidebar's layout (the
                    // section reserves space), which is chrome; a value change
                    // inside an existing section is the sidebar rect only.
                    let was_empty = model.metrics.targets.is_empty();
                    if apply_metrics(&mut model.metrics, self.cache.metrics()) {
                        let now_empty = model.metrics.targets.is_empty();
                        applied.raise(if was_empty != now_empty {
                            Channel::Chrome
                        } else {
                            channel(&topic)
                        });
                    }
                }
                TopicId::Usage => {
                    if let Some(view) = self.cache.usage() {
                        applied.usage_polled = true;
                        if apply_usage(model, view) {
                            applied.raise(channel(&topic));
                            applied.usage = true;
                        }
                    }
                }
                TopicId::Sessions => {
                    let mut sessions = crate::detail::DaemonSessions::Unknown;
                    apply_sessions(&mut sessions, self.cache.sessions());
                    applied.sessions = Some(sessions);
                }
                TopicId::Sidebar => {
                    if let Some(view) = self.cache.sidebar() {
                        let old_worktree_count = model.sidebar_db_worktrees.len();
                        let tree_changed = apply_cached_tree_inputs(model, &self.cache);
                        let new_worktree_count = model.sidebar_db_worktrees.len();
                        let rows_changed = apply_sidebar(&mut model.sidebar_rows, view);
                        let layout_changed =
                            !view.truncated && old_worktree_count != new_worktree_count;
                        if tree_changed {
                            applied.tree = true;
                        }
                        if rows_changed || layout_changed || tree_changed {
                            applied.raise(if layout_changed {
                                Channel::Chrome
                            } else {
                                channel(&topic)
                            });
                        }
                    }
                }
                TopicId::Containers => {
                    if let Some(view) = self.cache.containers()
                        && apply_containers(model, view, &self.cfg.profile)
                    {
                        applied.raise(channel(&topic));
                    }
                }
                TopicId::Worktrees => {
                    let old_worktree_count = model.sidebar_db_worktrees.len();
                    if apply_cached_tree_inputs(model, &self.cache) {
                        let layout_changed = old_worktree_count != model.sidebar_db_worktrees.len();
                        applied.tree = true;
                        applied.raise(if layout_changed {
                            Channel::Chrome
                        } else {
                            channel(&topic)
                        });
                    }
                }
                _ => {}
            }
        }
        // Hydration results can land between daemon frames. Reassert the
        // last-good daemon snapshot on every loop pass so a local model swap
        // cannot silently restore stale worktree membership.
        if apply_cached_tree_inputs(model, &self.cache) {
            applied.tree = true;
            applied.raise(Channel::Sidebar);
        }
        let lead = model.sidebar_status.lead_local.as_ref().map(|local| {
            thegn_core::lead_bar::bar_from_view(
                self.cache.lead(),
                local,
                thegn_core::util::now_ms() / 1000,
            )
        });
        if model.sidebar_status.lead != lead {
            model.sidebar_status.lead = lead;
            applied.raise(Channel::Chrome);
        }
        applied
    }

    /// Bring the model's banner in line with the feed's. Returns whether it
    /// changed. The slot belongs to the configuration diagnostic, which the
    /// loop rewrites on every reload and hydration: while the views are down
    /// both are shown, and on recovery only the view part goes.
    fn show_banner(&mut self, slot: &mut Option<String>) -> bool {
        if self.banner.is_none() && self.shown.is_none() {
            return false;
        }
        let config = match self.shown.take() {
            Some(shown) if slot.as_ref() == Some(&shown.text) => shown.config,
            // The loop wrote the slot since: that is the current diagnostic.
            _ => slot.clone(),
        };
        let next = match (&self.banner, &config) {
            (Some(view), Some(config)) => {
                let view = crate::seg::clip_end(view, SHARED_BANNER_COLS);
                Some(format!("{view} | {config}"))
            }
            (Some(view), None) => Some(view.clone()),
            (None, _) => config.clone(),
        };
        if self.banner.is_some() {
            self.shown = next.clone().map(|text| ShownBanner { text, config });
        }
        let changed = *slot != next;
        *slot = next;
        changed
    }

    /// Apply daemon-owned provider fields after the controller has rebuilt the
    /// rows from the registry-shaped tree inputs.
    pub(crate) fn apply_cached_sidebar_metadata(
        &self,
        model: &mut crate::chrome::FrameModel,
    ) -> bool {
        self.cache
            .sidebar()
            .is_some_and(|view| apply_sidebar(&mut model.sidebar_rows, view))
    }

    /// Ask the service for a fresh build of a time-driven topic: an explicit
    /// `refresh` view command, still paced by the topic's registry row
    /// (`daemon::views`), so it works the same over a socket as in-process.
    /// A no-op while the topic is not subscribed or the link is not live.
    pub(crate) fn refresh(&mut self, topic: &TopicId) {
        if !self.subscribed.contains(topic) {
            return;
        }
        let Link::Live(live) = &self.link else {
            return;
        };
        if let Err(refused) =
            live.stream
                .control()
                .try_send(StreamCommand::Views(ViewCommand::Refresh {
                    topics: vec![topic.clone()],
                }))
        {
            tracing::debug!(target: "thegn::views", ?refused, %topic, "refresh not queued");
        }
    }

    /// Adopt a connection the connect task delivered.
    fn take_connection(&mut self) {
        loop {
            match self.inbox.try_recv() {
                Ok(Msg::Connected(connected)) => {
                    if self.wanted.is_empty() {
                        // Nothing is wanted any more: let it drop.
                        continue;
                    }
                    let Connected {
                        handle,
                        stream,
                        skew,
                    } = *connected;
                    match skew {
                        Skew::Degraded { missing } if !self.degraded_logged => {
                            tracing::warn!(target: "thegn::views", ?missing, "daemon is missing optional features; view feed is degraded");
                            self.degraded_logged = true;
                        }
                        Skew::Ok | Skew::Degraded { .. } | Skew::RestartDaemon { .. } => {}
                    }
                    self.cache.clear();
                    self.subscribed.clear();
                    self.banner = None;
                    self.link = Link::Live(Box::new(Live {
                        _service: handle,
                        stream,
                    }));
                }
                Ok(Msg::Refused(message)) => {
                    if matches!(self.link, Link::Connecting) {
                        tracing::warn!(target: "thegn::views", %message, "view stream unavailable due to version skew");
                        // The service may be upgraded while this UI runs.
                        self.link = Link::GaveUp;
                        self.banner = Some(message);
                        self.arm_retry();
                    }
                }
                Ok(Msg::GaveUp(reason)) => {
                    if matches!(self.link, Link::Connecting) {
                        self.link = Link::GaveUp;
                        self.banner = Some(format!("{VIEW_CONNECT_ERROR_PREFIX}{reason}"));
                        self.arm_retry();
                    }
                }
                Ok(Msg::Retry(seq)) => {
                    if self.retry.as_ref().is_some_and(|retry| retry.seq == seq) {
                        self.connect();
                    }
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
            }
        }
    }

    fn on_ended(&mut self, why: &StreamEnded) {
        tracing::debug!(target: "thegn::views", ?why, "view stream ended");
        self.subscribed.clear();
        self.retry = None;
        if self.wanted.is_empty() {
            self.link = Link::Idle;
            return;
        }
        // The widgets keep their last data, so every end says so.
        if why.reconnects() {
            self.banner = Some(VIEW_RECONNECTING_BANNER.into());
            self.connect();
        } else if why.access_revoked() {
            self.link = Link::Revoked;
            self.banner = Some(VIEW_REVOKED_BANNER.into());
        } else if matches!(why, StreamEnded::Protocol(_)) {
            // The same peer would break or refuse the next stream too.
            tracing::warn!(target: "thegn::views", ?why, "view stream stopped by a protocol failure; not retried");
            self.link = Link::GaveUp;
            self.banner = Some(VIEW_PROTOCOL_BANNER.into());
        } else {
            self.link = Link::GaveUp;
            self.banner = Some(VIEW_ENDED_BANNER.into());
            self.arm_retry();
        }
    }
}

/// Replace the tree's registry-shaped inputs from one complete daemon sidebar
/// snapshot. The row builder remains the sole owner of filtering, collapse,
/// ordering and row identity; this only replaces its source data.
fn apply_sidebar_tree_inputs(model: &mut crate::chrome::FrameModel, view: &SidebarView) -> bool {
    if view.truncated {
        return false;
    }
    let folders: Vec<thegn_core::models::FolderRow> = view
        .folders
        .iter()
        .map(|folder| thegn_core::models::FolderRow {
            folder_id: folder.folder_id,
            repo_path: folder.repo_root.clone(),
            name: folder.name.clone(),
            position: folder.position,
            created_at: 0,
        })
        .collect();
    let worktrees: Vec<crate::sidebar::DbWorktree> = view
        .worktrees
        .iter()
        .map(|wire| crate::sidebar::DbWorktree {
            slug: wire.workspace_slug.clone(),
            branch: wire.branch.clone(),
            repo_path: wire.repo_root.clone(),
            tab_name: wire.tab_name.clone(),
            path: wire.path.clone(),
            folder_id: wire.folder.as_deref().and_then(|name| {
                view.folders
                    .iter()
                    .find(|folder| folder.repo_root == wire.repo_root && folder.name == name)
                    .map(|folder| folder.folder_id)
            }),
            sandbox_backend: wire.sandbox_backend.clone(),
            env_name: wire.env_name.clone(),
            sandbox_profile: wire.sandbox_profile.clone(),
            env_degraded: wire.env_degraded,
            external: wire.external,
            // The daemon snapshot carries no checkout-presence fact; a row it
            // lists is registered, so it renders as present.
            folder_gone: false,
        })
        .collect();
    let changed = model.sidebar_db_worktrees != worktrees || model.sidebar_db_folders != folders;
    if changed {
        model.sidebar_db_worktrees = worktrees;
        model.sidebar_db_folders = folders;
    }
    if crate::remote_mode::active() {
        // Hydration lists the projects of a local client. A remote one has
        // only the stream, which names each worktree's project.
        let projects = streamed_projects(view);
        if model.sidebar_workspaces != projects {
            model.sidebar_workspaces = projects;
            return true;
        }
    }
    changed
}

/// The `(slug, name, kind, repo path)` project list of the streamed worktrees,
/// in stream order. A project without a worktree is not on the wire.
fn streamed_projects(view: &SidebarView) -> Vec<(String, String, String, String)> {
    let mut projects: Vec<(String, String, String, String)> = Vec::new();
    for row in &view.worktrees {
        if !projects
            .iter()
            .any(|(slug, ..)| *slug == row.workspace_slug)
        {
            let (name, kind) = view.workspace_of(row);
            projects.push((
                row.workspace_slug.clone(),
                name.to_owned(),
                kind.to_owned(),
                row.repo_root.clone(),
            ));
        }
    }
    projects
}

/// Use the composed sidebar rows for their rich tree data, gated by the
/// registry topic when it has a complete body. A gap or truncated sidebar
/// leaves the previous model untouched.
fn apply_cached_tree_inputs(model: &mut crate::chrome::FrameModel, cache: &ViewCache) -> bool {
    let Some(sidebar) = cache.sidebar().filter(|view| !view.truncated) else {
        return false;
    };
    if let Some(worktrees) = cache.worktrees().filter(|view| !view.truncated) {
        let allowed: std::collections::HashSet<&str> = worktrees
            .worktrees
            .iter()
            .map(|worktree| worktree.path.as_str())
            .collect();
        let mut membership = sidebar.clone();
        membership
            .worktrees
            .retain(|row| allowed.contains(row.path.as_str()));
        apply_sidebar_tree_inputs(model, &membership)
    } else {
        apply_sidebar_tree_inputs(model, sidebar)
    }
}

/// Fold provider and git facts onto existing renderer rows. Complete tree
/// membership is handled separately by `apply_sidebar_tree_inputs`; this
/// metadata fold leaves client-owned row and interaction state intact.
pub(crate) fn apply_sidebar(rows: &mut [crate::sidebar::SidebarRow], view: &SidebarView) -> bool {
    if view.truncated || view.worktrees.is_empty() {
        return false;
    }
    let mut changed = false;
    for row in rows
        .iter_mut()
        .filter(|row| row.kind == crate::sidebar::RowKind::Worktree)
    {
        let Some(path) = row.worktree_path.as_deref() else {
            continue;
        };
        let Some(wire) = view.worktrees.iter().find(|wire| wire.path == path) else {
            continue;
        };
        let before = (
            row.workspace_slug.clone(),
            row.git,
            row.pr_number,
            row.ci_state,
            row.env_name.clone(),
            row.sandbox_backend.clone(),
            row.sandbox_profile.clone(),
            row.env_degraded,
        );
        row.workspace_slug.clone_from(&wire.workspace_slug);
        let glyphs = row
            .git
            .get_or_insert_with(crate::sidebar::GitGlyphs::default);
        glyphs.dirty = wire.dirty > 0;
        glyphs.ahead = wire.ahead as usize;
        glyphs.behind = wire.behind as usize;
        row.pr_number = wire.pr.as_ref().map(|pr| pr.number);
        row.ci_state = wire.ci.as_deref().and_then(|ci| match ci {
            "pass" => Some(crate::sidebar::CiBadge::Pass),
            "fail" => Some(crate::sidebar::CiBadge::Fail),
            "running" => Some(crate::sidebar::CiBadge::Running),
            "pending" => Some(crate::sidebar::CiBadge::Pending),
            _ => None,
        });
        row.env_name.clone_from(&wire.env_name);
        row.sandbox_backend.clone_from(&wire.sandbox_backend);
        row.sandbox_profile.clone_from(&wire.sandbox_profile);
        row.env_degraded = wire.env_degraded;
        changed |= before
            != (
                row.workspace_slug.clone(),
                row.git,
                row.pr_number,
                row.ci_state,
                row.env_name.clone(),
                row.sandbox_backend.clone(),
                row.sandbox_profile.clone(),
                row.env_degraded,
            );
    }
    changed
}

/// Hand the loop a message and wake it.
fn send(tx: &Sender<Msg>, waker: &Arc<dyn Waker>, msg: Msg) {
    if tx.send(msg).is_ok() {
        waker.wake();
    }
}

/// One attempt: build the handle and open an (initially empty) view stream.
/// Topics are chosen afterwards by [`ViewFeed::sync_subscriptions`], so the
/// subscription logic exists once, for the first connection and every later
/// config change alike.
enum ConnectResult {
    Ready(Connected),
    /// The service lacks features this frontend needs; the message names the
    /// fix (restart the local daemon, or upgrade a remote server).
    Refused(String),
}

async fn connect_once(
    cfg: &Config,
    waker: Arc<dyn Waker>,
    connect_flag: Option<&str>,
) -> Result<ConnectResult, String> {
    let handle = open_for_tui(cfg, waker, connect_flag)
        .await
        .map_err(|error| error.to_string())?;
    let skew = handle
        .skew(REQUIRED_VIEW_FEATURES)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(message) = feature_refusal(&skew, handle.transport_kind()) {
        return Ok(ConnectResult::Refused(message));
    }
    let stream = handle.views(&[]).await.map_err(|error| error.to_string())?;
    Ok(ConnectResult::Ready(Connected {
        handle,
        stream,
        skew,
    }))
}

/// Whether the greeting's features refuse this connection, and with what
/// message. A local daemon is refused only for an essential feature, and the
/// fix is a restart. A remote peer is refused for any required feature it
/// lacks (its sidebar and views are all the chrome a remote frontend has), and
/// the fix names the server version to upgrade to.
pub(crate) fn feature_refusal(skew: &Skew, transport: TransportKind) -> Option<String> {
    match (transport, skew) {
        (TransportKind::Remote, skew) => remote_feature_refusal(skew.missing()),
        (_, Skew::RestartDaemon { missing }) => Some(restart_daemon_status(missing)),
        (_, Skew::Ok | Skew::Degraded { .. }) => None,
    }
}

fn restart_daemon_status(missing: &[String]) -> String {
    let feature = missing
        .first()
        .map(String::as_str)
        .unwrap_or(FEATURE_VIEWS_V1);
    format!(
        "daemon is too old for views ({feature} missing); restart the daemon (sessions migrate)"
    )
}

// --- folding topics into the model ---------------------------------------------------

/// Fold the cached `containers` topic into the Sandbox section's model: the
/// service host's listing replaces the one the local ticker would have drawn.
/// Ownership is stamped against the daemon-fed worktree registry exactly as
/// the local listing is, and the active worktree's container health follows.
/// `true` when anything drawn changed.
pub(crate) fn apply_containers(
    model: &mut crate::chrome::FrameModel,
    view: &ContainersView,
    profile: &str,
) -> bool {
    let mut containers: Vec<thegn_core::sandbox::ContainerInfo> = view
        .items
        .iter()
        .map(|item| thegn_core::sandbox::ContainerInfo {
            name: item.name.clone(),
            image: item.image.clone(),
            status: item.status.clone(),
            ours: item.ours,
            backend: item.backend.clone(),
            cpu: String::new(),
            mem: String::new(),
            net: String::new(),
            containment: "worktree+caches".into(),
            mounts: String::new(),
        })
        .collect();
    crate::handlers::sandbox_panel::stamp_ownership(
        &mut containers,
        &model.sidebar_db_worktrees,
        profile,
    );
    let health = crate::run::container_health_for(&model.active_container_name, &containers);
    let changed = !model.containers_listed
        || model.containers != containers
        || model.container_health != health;
    model.containers_listed = true;
    model.containers = containers;
    model.container_health = health;
    changed
}

/// Fold the cached `weather` topic into the model's reading. `true` when the
/// reading changed.
///
/// A body with no reading never clears the one on screen: weather is
/// last-good by design (a failed fetch, an offline start with a cold cache),
/// and a service that has nothing to say must not blank a widget that has
/// something.
pub(crate) fn apply_weather(
    slot: &mut Option<WeatherSnapshot>,
    view: Option<&WeatherView>,
) -> bool {
    let Some(next) = view
        .and_then(|view| view.reading.as_ref())
        .map(thegn_core::weather::from_reading)
    else {
        return false;
    };
    if slot.as_ref() == Some(&next) {
        return false;
    }
    *slot = Some(next);
    true
}

/// Fold the cached `usage` topic into the model. `true` when something the
/// model holds changed.
///
/// The accounts and their history move together. The transcript rollup is only
/// replaced by a body that carries one: the service scans hourly and keeps the
/// last result, so a body without one means "not yet", never "blank it". The
/// proxy spend follows the body exactly (a disabled proxy clears the block).
pub(crate) fn apply_usage(model: &mut crate::chrome::FrameModel, view: &UsageView) -> bool {
    let snapshot = thegn_core::usage_wire::from_view(view);
    // A failed fetch keeps the account's last good windows (marked stale)
    // rather than blanking them.
    let accounts = thegn_core::usage::merge_last_good(
        &model.usage,
        snapshot.accounts,
        thegn_core::util::now(),
    );
    // A poll that returns identical numbers must leave the frame alone, or a
    // five-minute cadence becomes a five-minute repaint source on an idle
    // machine: the fetch timestamps are stored but never count as a change.
    let accounts_moved = model.usage.len() != accounts.len()
        || model.usage.iter().zip(&accounts).any(|(old, new)| {
            old.provider != new.provider
                || old.account_label != new.account_label
                || old.plan != new.plan
                || old.windows != new.windows
                || old.state != new.state
                || old.stale != new.stale
                || old.note != new.note
                || old.key != new.key
                || old.email != new.email
                || old.org != new.org
                || old.seat_tier != new.seat_tier
                || old.rate_limit_tier != new.rate_limit_tier
                || old.home != new.home
                || old.tokens != new.tokens
        });
    let mut changed = accounts_moved || model.usage_history != snapshot.history;
    model.usage = accounts;
    model.usage_history = snapshot.history;
    if let Some((rollup, skipped)) = snapshot.tokens {
        let next = crate::detail::TokenRollupView { rollup, skipped };
        if model.usage_tokens.as_ref() != Some(&next) {
            model.usage_tokens = Some(next);
            changed = true;
        }
    }
    if model.model_proxy_spend != snapshot.proxy_spend {
        model.model_proxy_spend = snapshot.proxy_spend;
        changed = true;
    }
    changed
}

/// Fold the cached `metrics` topic into the model. `true` when it changed.
///
/// No body (the topic has not arrived) changes nothing; an explicit empty
/// target list (the service has none configured) clears the section.
pub(crate) fn apply_metrics(
    state: &mut crate::metrics::MetricsState,
    view: Option<&MetricsView>,
) -> bool {
    use crate::metrics::{MetricHealth, MetricTargetState, MetricsState};
    use thegn_core::metrics::MetricSample;
    let Some(view) = view else {
        return false;
    };
    let next = MetricsState {
        targets: view
            .targets
            .iter()
            .map(|target| MetricTargetState {
                name: target.name.clone(),
                url: target.url.clone(),
                samples: target
                    .samples
                    .iter()
                    .map(|sample| MetricSample {
                        name: sample.name.clone(),
                        value: sample.value,
                        labels: sample.labels.clone(),
                    })
                    .collect(),
                health: match target.health {
                    MetricHealthView::Up => MetricHealth::Up,
                    MetricHealthView::Stale => MetricHealth::Stale,
                    MetricHealthView::Error => MetricHealth::Error,
                },
                error: target.error.clone(),
            })
            .collect(),
    };
    if *state == next {
        return false;
    }
    *state = next;
    true
}

#[cfg(test)]
#[path = "view_feed_tests.rs"]
mod tests;
