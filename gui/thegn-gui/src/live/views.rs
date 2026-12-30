//! The chrome feed: how the sidebar, masthead and panel data reach the app.
//!
//! **This is the one module that names the daemon's view-stream wire types.**
//! Everything above it (the store, the zones, the tests) sees only the GUI's
//! own [`Topic`] / [`ViewBody`]; a change to the wire (per-section panel
//! topics, an epoch in the frames, renumbered tags) is an edit to the
//! conversions and the loop below and nothing else.
//!
//! Two sources, one seam ([`Chrome`]), chosen per greeting by what the daemon
//! advertises:
//!
//! - **Stream** (`Hello.features` has `views.v1`): one `/v1/views` socket
//!   carries the roster, the worktrees, the daemon status and the panel of the
//!   worktree being looked at. The app says which panel by subscribing and
//!   unsubscribing; the daemon does no work for a topic nobody holds.
//! - **Poll** (an older daemon): today's behaviour. A roster/worktree list on
//!   every hint, a panel fetched when asked for. The results are numbered by a
//!   [`Publisher`] into the very same [`NetEvent::View`] bodies, so
//!   everything downstream is one code path.
//!
//! Every body is replace-whole and the loop keeps no delivery assumptions: it
//! forwards each topic's current value whenever the cache says it changed.
//! Bodies carry an epoch so a daemon that restarted, or a topic the daemon
//! created again, and so restarted its revisions, is not mistaken for a stale
//! one: the epoch rises with every connection greeting and whenever the wire's
//! own `(epoch, incarnation)` for a topic changes.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use futures::future::{self, Either};
use thegn_client::{ViewEvent, ViewStream};
use thegn_proto::view::{
    CiRunState, GitStatusView, PanelSection as WirePanelSection, PanelView, ReviewView, Section,
    SidebarView, TopicId, ViewData,
};

use super::widgets;
use super::{
    Ctx, DETACH_TIMEOUT, auth_event, auth_failure, jittered, open_stream, settle_backoff,
    stream_notice, timeout,
};
use crate::net::{
    CiRun, GitFile, GitStatus, NetEvent, PanelData, PanelErr, PanelErrKind, PanelPart,
    PanelSection, PrInfo, Publisher, StatusSummary, Topic, ViewBody,
};
use crate::platform::{sleep, spawn};
use thegn_client::platform::{jitter_unit, monotonic_ms};

// ---- wire <-> domain -------------------------------------------------------

/// The GUI's name for a wire topic.
pub(super) fn topic_from_wire(t: &TopicId) -> Topic {
    match t {
        TopicId::Sessions => Topic::Sessions,
        TopicId::Worktrees => Topic::Worktrees,
        TopicId::Status => Topic::Status,
        TopicId::Weather => Topic::Weather,
        TopicId::Metrics => Topic::Metrics,
        TopicId::Usage => Topic::Usage,
        TopicId::Calendar { year, month } => Topic::Calendar {
            year: *year,
            month: *month,
        },
        TopicId::Pipeline => Topic::Pipeline,
        TopicId::Shares => Topic::Shares,
        TopicId::Notifications => Topic::Notifications,
        TopicId::Config => Topic::Config,
        TopicId::Plugins => Topic::Plugins,
        TopicId::Panel(worktree) => Topic::panel(worktree.clone()),
        TopicId::PanelSection { worktree, section } => Topic::Panel {
            worktree: worktree.clone(),
            section: match section {
                WirePanelSection::Git => PanelSection::Git,
                WirePanelSection::Pr => PanelSection::Pr,
                WirePanelSection::Ci => PanelSection::Ci,
                WirePanelSection::Review => PanelSection::Review,
            },
        },
        TopicId::Sidebar => Topic::Sidebar,
        other => Topic::Other(other.wire()),
    }
}

/// The wire name for a non-panel GUI topic. Panel topics need the roster's
/// path-to-id table and are mapped by [`wire`].
pub(super) fn topic_to_wire(t: &Topic) -> Option<TopicId> {
    match t {
        Topic::Sessions => Some(TopicId::Sessions),
        Topic::Worktrees => Some(TopicId::Worktrees),
        Topic::Status => Some(TopicId::Status),
        Topic::Weather => Some(TopicId::Weather),
        Topic::Metrics => Some(TopicId::Metrics),
        Topic::Usage => Some(TopicId::Usage),
        Topic::Calendar { year, month } => Some(TopicId::Calendar {
            year: *year,
            month: *month,
        }),
        Topic::Pipeline => Some(TopicId::Pipeline),
        Topic::Shares => Some(TopicId::Shares),
        Topic::Notifications => Some(TopicId::Notifications),
        Topic::Config => Some(TopicId::Config),
        Topic::Plugins => Some(TopicId::Plugins),
        Topic::Sidebar => Some(TopicId::Sidebar),
        Topic::Panel { .. } | Topic::Other(_) => None,
    }
}

fn ci_word(s: CiRunState) -> &'static str {
    match s {
        CiRunState::Pass => "success",
        CiRunState::Fail => "failure",
        CiRunState::Running => "in_progress",
        CiRunState::Pending => "pending",
        CiRunState::Cancelled => "cancelled",
        CiRunState::Skipped => "skipped",
        CiRunState::Unknown => "unknown",
    }
}

/// A section as the panel zone's `Result`: `ready` for its data, `empty` for
/// "nothing to show", an error for the rest. A state this build does not know
/// reads as unavailable, never as a failure of the panel.
fn section<T, U>(
    s: &Section<T>,
    ready: impl FnOnce(&T) -> U,
    empty: Result<U, PanelErr>,
) -> Result<U, PanelErr> {
    match s {
        Section::Ready(v) => Ok(ready(v)),
        Section::NotConfigured => empty,
        Section::Unavailable { detail } => Err(PanelErr {
            kind: PanelErrKind::Unavailable,
            detail: detail.clone(),
        }),
        Section::Unknown => Err(PanelErr {
            kind: PanelErrKind::Unavailable,
            detail: "a state this client does not know".into(),
        }),
    }
}

fn git_files(v: &GitStatusView) -> Vec<GitFile> {
    v.files
        .iter()
        .map(|f| GitFile {
            code: f.code.clone(),
            path: f.path.clone(),
            blob: f.blob.clone(),
        })
        .collect()
}

/// The panel the zones draw, from the daemon's panel body.
pub(super) fn panel_from_wire(v: &PanelView) -> PanelData {
    PanelData {
        git: section(&v.git, git_files, Ok(Vec::new())),
        index_tree: match &v.git {
            Section::Ready(git) => git.index_tree.clone(),
            _ => None,
        },
        pr: section(
            &v.pr,
            |p| {
                Some(PrInfo {
                    number: p.number,
                    title: p.title.clone(),
                    state: p.state.clone(),
                    draft: p.is_draft,
                })
            },
            Ok(None),
        ),
        ci: section(
            &v.ci,
            |c| {
                c.runs
                    .iter()
                    .map(|r| CiRun {
                        name: [&r.name, &r.title, &r.id]
                            .into_iter()
                            .find(|s| !s.is_empty())
                            .cloned()
                            .unwrap_or_else(|| "?".into()),
                        state: ci_word(r.state).to_string(),
                    })
                    .collect()
            },
            Err(PanelErr {
                kind: PanelErrKind::NotConfigured,
                detail: String::new(),
            }),
        ),
    }
}

fn topic_from_wire_with_paths(chrome: &Chrome, t: &TopicId) -> Topic {
    let topic = topic_from_wire(t);
    let Topic::Panel { worktree, section } = topic else {
        return topic;
    };
    let paths = chrome.worktree_ids.borrow();
    let path = paths
        .iter()
        .find_map(|(path, id)| (id == &worktree).then_some(path.clone()))
        .unwrap_or(worktree);
    Topic::Panel {
        worktree: path,
        section,
    }
}

fn sidebar_body(v: &SidebarView) -> ViewBody {
    match serde_json::to_value(v)
        .and_then(serde_json::from_value::<crate::sidebar_state::SidebarDetail>)
    {
        Ok(detail) => ViewBody::Sidebar(detail),
        Err(error) => {
            log::debug!("the sidebar topic did not read: {error}");
            ViewBody::Unknown
        }
    }
}

/// The roster row the GUI keeps, from the daemon's (the client crate's own
/// mirror carries the fields the sidebar reads).
pub(crate) fn session_from_wire(
    s: &thegn_proto::control_dto::SessionInfo,
) -> thegn_client::SessionInfo {
    thegn_client::SessionInfo {
        id: s.id.clone(),
        worktree: s.worktree.clone(),
        program: s.program.clone(),
        cwd: s.cwd.clone(),
        rows: s.rows,
        cols: s.cols,
        attached_clients: s.attached_clients,
        exited_at_ms: s.exited_at_ms,
        exit_code: s.exit_code,
    }
}

/// The GUI's body for a parsed wire body. Topics the GUI draws nothing from
/// (any a newer daemon adds) are [`ViewBody::Unknown`].
pub(super) fn body_from_wire(d: &ViewData) -> ViewBody {
    match d {
        ViewData::Sessions(v) => {
            ViewBody::Sessions(v.sessions.iter().map(session_from_wire).collect())
        }
        ViewData::Worktrees(v) => ViewBody::Worktrees(v.worktrees.clone()),
        ViewData::Status(v) => ViewBody::Status(StatusSummary {
            daemon_version: v.daemon_version.clone(),
            daemon_id: v.daemon_id.clone(),
            session_count: v.session_count,
            accepting: v.accepting,
        }),
        ViewData::Panel(v) => ViewBody::Panel(PanelPart::Whole(panel_from_wire(v))),
        ViewData::PanelGit(v) => ViewBody::Panel(PanelPart::Git(section(
            v,
            |git| GitStatus {
                files: git_files(git),
                index_tree: git.index_tree.clone(),
            },
            Ok(GitStatus::default()),
        ))),
        ViewData::PanelPr(v) => ViewBody::Panel(PanelPart::Pr(section(
            v,
            |p| {
                Some(PrInfo {
                    number: p.number,
                    title: p.title.clone(),
                    state: p.state.clone(),
                    draft: p.is_draft,
                })
            },
            Ok(None),
        ))),
        ViewData::PanelCi(v) => ViewBody::Panel(PanelPart::Ci(section(
            v,
            |c| {
                c.runs
                    .iter()
                    .map(|r| CiRun {
                        name: [&r.name, &r.title, &r.id]
                            .into_iter()
                            .find(|s| !s.is_empty())
                            .cloned()
                            .unwrap_or_else(|| "?".into()),
                        state: ci_word(r.state).to_owned(),
                    })
                    .collect()
            },
            Err(PanelErr {
                kind: PanelErrKind::NotConfigured,
                detail: String::new(),
            }),
        ))),
        ViewData::PanelReview(v) => ViewBody::PanelReview(Box::new(review_from_wire(v))),
        ViewData::Sidebar(v) => sidebar_body(v),
        ViewData::Weather(v) => {
            ViewBody::Weather(v.reading.as_ref().map(widgets::weather_from_wire))
        }
        ViewData::Metrics(v) => ViewBody::Metrics(widgets::metrics_from_wire(v)),
        ViewData::Usage(v) => ViewBody::Usage(widgets::usage_from_wire(v)),
        ViewData::Plugins(v) => ViewBody::Plugins(widgets::plugins_from_wire(v)),
        ViewData::Calendar(v) => ViewBody::Calendar(Box::new(v.clone())),
        ViewData::Pipeline(v) => ViewBody::Pipeline(v.clone()),
        ViewData::Shares(v) => ViewBody::Shares(v.clone()),
        ViewData::Notifications(v) => {
            ViewBody::Notifications(crate::net::views::NotificationsData {
                items: v
                    .items
                    .iter()
                    .map(|n| crate::net::views::NotificationData {
                        id: n.id,
                        kind: n.kind.clone(),
                        title: n.title.clone(),
                        body: n.body.clone(),
                        worktree: n.worktree.clone(),
                        repo: n.repo.clone(),
                        url: n.url.clone(),
                        created_at: n.created_at,
                        read: n.read,
                    })
                    .collect(),
                unread: v.unread,
                truncated: v.truncated,
            })
        }
        ViewData::Config(v) => ViewBody::Config(crate::net::ConfigData {
            keybinds: v.keybinds.clone(),
            keybind_layers: v.keybind_layers.clone(),
            worktree_keybind_layers: v.worktree_keybind_layers.clone(),
            theme: v.theme.palette().map(|palette| crate::net::DaemonTheme {
                name: v.theme.preset.clone(),
                palette: Box::new(palette),
            }),
        }),
        // A body of a topic this build knows that it could not decode.
        ViewData::Malformed => ViewBody::Malformed,
        // Any topic a newer daemon adds: nothing the GUI draws yet.
        _ => ViewBody::Unknown,
    }
}

fn review_from_wire(v: &ReviewView) -> crate::net::review::ReviewSnapshot {
    use crate::net::review::{ReviewComment, ReviewSnapshot, ReviewSubmission, ReviewThread};
    let comment = |c: &thegn_proto::view::ReviewCommentView| ReviewComment {
        id: c.id.clone(),
        author: c.author.clone(),
        body: c.body.clone(),
        created_at: c.created_at.clone(),
    };
    ReviewSnapshot {
        base: v.base.clone(),
        head_oid: v.head_oid.clone(),
        mergeability: v.mergeability.clone(),
        labels: v.labels.clone(),
        body: v.body.clone(),
        reviews: v
            .reviews
            .iter()
            .map(|r| ReviewSubmission {
                author: r.author.clone(),
                state: r.state.clone(),
                body: r.body.clone(),
                submitted_at: r.submitted_at.clone(),
            })
            .collect(),
        comments: v.comments.iter().map(comment).collect(),
        threads: v
            .threads
            .iter()
            .map(|t| ReviewThread {
                id: t.id.clone(),
                path: t.path.clone(),
                line: t.line,
                resolved: t.resolved,
                comments: t.comments.iter().map(comment).collect(),
            })
            .collect(),
        conversation_fetched_at: v.conversation_fetched_at,
        truncated: v.truncated,
        ..ReviewSnapshot::default()
    }
}

// ---- the seam --------------------------------------------------------------

/// Where chrome data comes from right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// No greeting yet: topics asked for are remembered.
    Pending,
    /// The view stream.
    Stream,
    /// Polling the list endpoints.
    Poll,
}

/// What the stream task is told.
#[derive(Debug)]
enum Poke {
    /// Make the subscriptions match what the app follows.
    Sync,
    /// Ask for a fresh body of this topic.
    Resubscribe(Topic),
    /// Ask for a fresh body of everything followed.
    ResubscribeAll,
    /// Forget a service-ended topic so a later roster can subscribe it again.
    Forget(Topic),
}

/// The chrome feed's state, one per driver.
pub(super) struct Chrome {
    mode: Cell<Mode>,
    /// The topics the app follows (its panel; the base topics are implied).
    want: RefCell<BTreeSet<Topic>>,
    /// The stream task's mailbox and stop switch while it runs.
    task: RefCell<Option<(mpsc::UnboundedSender<Poke>, oneshot::Sender<()>)>>,
    /// Numbers the bodies of the poll path.
    publisher: RefCell<Publisher>,
    /// The daemon offers the `sidebar` topic (`sidebar.v1`).
    sidebar: Cell<bool>,
    /// Stable id/path lookup from the latest worktree roster.
    worktree_ids: RefCell<HashMap<String, String>>,
}

/// The topics every client follows.
const BASE: [Topic; 3] = [Topic::Worktrees, Topic::Sessions, Topic::Status];

impl Chrome {
    pub(super) fn new() -> Self {
        Self {
            mode: Cell::new(Mode::Pending),
            want: RefCell::new(BTreeSet::new()),
            task: RefCell::new(None),
            publisher: RefCell::new(Publisher::new(1)),
            sidebar: Cell::new(false),
            worktree_ids: RefCell::new(HashMap::new()),
        }
    }

    /// Whether the daemon offers the sidebar topic and verbs (`sidebar.v1`).
    pub(super) fn sidebar_offered(&self) -> bool {
        self.sidebar.get()
    }

    pub(super) fn mode(&self) -> Mode {
        self.mode.get()
    }

    /// The base topics and what the app follows.
    fn topics(&self) -> Vec<Topic> {
        let ids = self.worktree_ids.borrow();
        BASE.iter()
            .cloned()
            .chain(self.sidebar.get().then_some(Topic::Sidebar))
            .chain(
                self.want
                    .borrow()
                    .iter()
                    .filter(|topic| topic.worktree().is_none_or(|path| ids.contains_key(path)))
                    .cloned(),
            )
            .collect()
    }

    fn poke(&self, p: Poke) {
        if let Some((tx, _)) = self.task.borrow().as_ref()
            && tx.unbounded_send(p).is_err()
        {
            log::debug!("the chrome stream task is gone; poke dropped");
        }
    }

    /// Stop the stream task (shutdown, or a daemon that stopped offering it).
    pub(super) fn stop(&self) {
        self.task.borrow_mut().take();
    }

    /// A greeting arrived: decide the source from what the daemon advertised.
    pub(super) fn on_hello(&self, ctx: &Rc<Ctx>, features: &[String]) {
        let offered = crate::net::DaemonFeatures::from_hello(features);
        let has_views = offered.views_v1;
        let sidebar = offered.sidebar_v1 && has_views;
        let sidebar_changed = self.sidebar.replace(sidebar) != sidebar;
        match (has_views, self.mode.get()) {
            (true, Mode::Stream) => {}
            (true, _) => {
                self.mode.set(Mode::Stream);
                let (poke_tx, pokes) = mpsc::unbounded();
                let (stop_tx, stop) = oneshot::channel();
                *self.task.borrow_mut() = Some((poke_tx, stop_tx));
                spawn(Box::pin(stream_loop(ctx.clone(), pokes, stop)));
            }
            (false, mode) => {
                if mode == Mode::Stream {
                    log::info!("the daemon no longer offers views.v1; polling");
                    self.stop();
                }
                self.mode.set(Mode::Poll);
                ctx.request_refresh();
                self.poll_wanted(ctx);
            }
        }
        if sidebar_changed && self.mode.get() == Mode::Stream {
            self.poke(Poke::Sync);
        }
    }

    /// The stream was refused although the daemon advertised it: poll instead.
    fn fall_back(&self, ctx: &Rc<Ctx>, why: &dyn std::fmt::Display) {
        log::warn!("the view stream is unavailable ({why}); polling");
        self.stop();
        self.mode.set(Mode::Poll);
        ctx.request_refresh();
        self.poll_wanted(ctx);
    }

    /// The app follows `topic` (or asks for a fresh body of it).
    pub(super) fn subscribe(&self, ctx: &Rc<Ctx>, topic: Topic) {
        self.want.borrow_mut().insert(topic.clone());
        match self.mode.get() {
            Mode::Stream => self.poke(Poke::Resubscribe(topic)),
            Mode::Poll => poll_topic(ctx, topic),
            Mode::Pending => {}
        }
    }

    /// The app stopped following `topic`.
    pub(super) fn unsubscribe(&self, topic: &Topic) {
        self.want.borrow_mut().remove(topic);
        if self.mode.get() == Mode::Stream {
            self.poke(Poke::Sync);
        }
    }

    /// A fresh body of everything.
    pub(super) fn refresh(&self, ctx: &Rc<Ctx>) {
        match self.mode.get() {
            Mode::Stream => self.poke(Poke::ResubscribeAll),
            Mode::Poll => {
                ctx.request_refresh();
                self.poll_wanted(ctx);
            }
            Mode::Pending => {}
        }
    }

    /// The roster again (an attach failed and must be reconciled).
    pub(super) fn resync_roster(&self, ctx: &Rc<Ctx>) {
        match self.mode.get() {
            Mode::Stream => self.poke(Poke::Resubscribe(Topic::Sessions)),
            _ => ctx.request_refresh(),
        }
    }

    fn poll_wanted(&self, ctx: &Rc<Ctx>) {
        let wanted: Vec<Topic> = self.want.borrow().iter().cloned().collect();
        for t in wanted {
            poll_topic(ctx, t);
        }
    }

    /// The next numbered body of the poll path.
    pub(super) fn publish(&self, topic: Topic, body: ViewBody) -> NetEvent {
        self.publisher.borrow_mut().publish(topic, body)
    }
}

// ---- the poll path ----------------------------------------------------------

/// Fetch one topic the app follows, as a poll-path body. Only panels are
/// fetched on demand; the lists come from the refresh task.
fn poll_topic(ctx: &Rc<Ctx>, topic: Topic) {
    let Topic::Panel { worktree, .. } = topic else {
        return;
    };
    let ctx = ctx.clone();
    spawn(Box::pin(async move {
        let c = &ctx.client;
        let (git, pr, ci) = future::join3(
            c.git_status(&worktree),
            c.pr_status(),
            c.ci_runs(&worktree, 5),
        )
        .await;
        fn json<T: serde::Serialize>(
            reply: Result<T, thegn_client::ClientError>,
        ) -> Result<serde_json::Value, PanelErr> {
            reply
                .map(|reply| serde_json::json!(reply))
                .map_err(|e| PanelErr::from_client(&e))
        }
        let data = PanelData::from_json(&worktree, json(git), json(pr), json(ci));
        let ev = ctx.chrome.publish(
            Topic::panel(worktree),
            ViewBody::Panel(PanelPart::Whole(data)),
        );
        ctx.sink.send(ev);
    }));
}

/// The poll path's list round: worktrees and sessions, coalesced by the
/// caller. Reconciles panes against the roster, as the stream path does.
pub(super) async fn poll_lists(ctx: &Rc<Ctx>) {
    let client = &ctx.client;
    let (w, s) = future::join(client.list_worktrees(), client.list_sessions()).await;
    match w {
        Ok(w) => ctx
            .sink
            .send(ctx.chrome.publish(Topic::Worktrees, ViewBody::Worktrees(w))),
        Err(e) => ctx.sink.send(auth_failure(&e).map_or_else(
            || NetEvent::Notice(format!("worktrees.list: {e}")),
            auth_event,
        )),
    }
    match s {
        Ok(s) => {
            ctx.reconcile(&s);
            ctx.sink
                .send(ctx.chrome.publish(Topic::Sessions, ViewBody::Sessions(s)));
        }
        Err(e) => ctx.sink.send(auth_failure(&e).map_or_else(
            || NetEvent::Notice(format!("sessions.list: {e}")),
            auth_event,
        )),
    }
}

// ---- the stream path --------------------------------------------------------

enum Step {
    Item(Result<Option<ViewEvent>, thegn_client::ClientError>),
    Poke(Option<Poke>),
    Stop,
}

/// The next view event, a poke, or the stop switch.
async fn step(
    stream: &mut ViewStream,
    pokes: &mut mpsc::UnboundedReceiver<Poke>,
    stop: &mut oneshot::Receiver<()>,
) -> Step {
    let next = Box::pin(stream.next());
    let poke = Box::pin(pokes.next());
    match future::select(future::select(next, poke), stop).await {
        Either::Left((Either::Left((item, _)), _)) => Step::Item(item),
        Either::Left((Either::Right((poke, _)), _)) => Step::Poke(poke),
        Either::Right(_) => Step::Stop,
    }
}

fn wire(topics: &[Topic], ids: &HashMap<String, String>) -> Vec<TopicId> {
    let mut wire = Vec::new();
    for topic in topics {
        if let Topic::Panel { worktree, section } = topic {
            if let Some(id) = ids.get(worktree) {
                let sections: &[PanelSection] = match section {
                    PanelSection::Whole => &[PanelSection::Git, PanelSection::Pr, PanelSection::Ci],
                    section => std::slice::from_ref(section),
                };
                wire.extend(sections.iter().map(|section| TopicId::PanelSection {
                    worktree: id.clone(),
                    section: match section {
                        PanelSection::Git => WirePanelSection::Git,
                        PanelSection::Pr => WirePanelSection::Pr,
                        PanelSection::Ci | PanelSection::Whole => WirePanelSection::Ci,
                        PanelSection::Review => WirePanelSection::Review,
                    },
                }));
            }
        } else if let Some(topic) = topic_to_wire(topic) {
            wire.push(topic);
        }
    }
    wire
}

fn wireable(topics: &[Topic], ids: &HashMap<String, String>) -> BTreeSet<Topic> {
    topics
        .iter()
        .filter(|topic| match topic {
            Topic::Panel { worktree, .. } => ids.contains_key(worktree),
            Topic::Other(_) => false,
            _ => topic_to_wire(topic).is_some(),
        })
        .cloned()
        .collect()
}

/// One stream task for the driver's life (until stopped): open `/v1/views`
/// with what is followed, forward every change as a [`NetEvent::View`], follow
/// what the app asks for, and come back after a drop.
async fn stream_loop(
    ctx: Rc<Ctx>,
    mut pokes: mpsc::UnboundedReceiver<Poke>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut epoch = Epoch::default();
    let mut backoff = super::BACKOFF_MIN;
    loop {
        let followed = ctx.chrome.topics();
        // Built before the await: the `RefCell` guard must not live across it.
        let subscription = {
            let ids = ctx.chrome.worktree_ids.borrow();
            wire(&followed, &ids)
        };
        let opened = match super::or_stop(
            open_stream(ctx.client.subscribe_views(&subscription)),
            &mut stop,
        )
        .await
        {
            None => return,
            Some(r) => r,
        };
        let mut stream = match opened {
            Ok(s) => s,
            Err(e) => {
                if let Some(v) = auth_failure(&e) {
                    ctx.sink.send(auth_event(v));
                    return;
                }
                // Advertised but refused (a proxy, a mid-upgrade daemon): poll.
                // A rate limit (the daemon's stream budget) is not "advertised
                // but refused": the stream is right, it is only full. It is
                // retried after the wait, below, never replaced by polling.
                let rate_limited = matches!(
                    crate::net::Fault::of(&e),
                    crate::net::Fault::RateLimited { .. }
                );
                if let crate::net::Fault::RateLimited { retry_after } = crate::net::Fault::of(&e) {
                    backoff = backoff.max(retry_after);
                }
                if !rate_limited
                    && matches!(
                        e,
                        thegn_client::ClientError::Http { .. }
                            | thegn_client::ClientError::VersionMismatch { .. }
                            | thegn_client::ClientError::Unsupported(_)
                    )
                {
                    ctx.chrome.fall_back(&ctx, &e);
                    return;
                }
                log::debug!("view stream open failed: {e}");
                if super::or_stop(sleep(jittered(backoff, jitter_unit())), &mut stop)
                    .await
                    .is_none()
                {
                    return;
                }
                backoff = (backoff * 2).min(super::BACKOFF_MAX);
                continue;
            }
        };
        let opened_at = monotonic_ms();
        let mut sent = {
            let ids = ctx.chrome.worktree_ids.borrow();
            wireable(&followed, &ids)
        };
        let ended = loop {
            match step(&mut stream, &mut pokes, &mut stop).await {
                Step::Stop => {
                    if timeout(DETACH_TIMEOUT, stream.close()).await.is_none() {
                        log::debug!("view stream: close timed out");
                    }
                    return;
                }
                Step::Poke(None) => return,
                Step::Poke(Some(p)) => apply_poke(&ctx, &stream, &mut sent, p),
                Step::Item(Ok(Some(ev))) => forward(&ctx, &stream, &mut epoch, ev),
                Step::Item(Ok(None)) => break None,
                Step::Item(Err(e)) => break Some(e),
            }
        };
        if let Some(e) = &ended {
            if let Some(v) = auth_failure(e) {
                ctx.sink.send(auth_event(v));
                return;
            }
            log::debug!("view stream ended: {e}");
        }
        backoff = settle_backoff(backoff, monotonic_ms().saturating_sub(opened_at));
        if super::or_stop(sleep(jittered(backoff, jitter_unit())), &mut stop)
            .await
            .is_none()
        {
            return;
        }
        backoff = (backoff * 2).min(super::BACKOFF_MAX);
    }
}

/// Carry out a poke: bring the subscriptions in line with what the app follows,
/// or ask for fresh bodies.
fn apply_poke(ctx: &Rc<Ctx>, stream: &ViewStream, sent: &mut BTreeSet<Topic>, poke: Poke) {
    let desired: BTreeSet<Topic> = ctx.chrome.topics().into_iter().collect();
    let log_err = |what: &str, r: Result<(), thegn_client::ClientError>| {
        if let Err(e) = r {
            log::debug!("view stream: {what}: {e}");
        }
    };
    let added: Vec<Topic> = desired.difference(sent).cloned().collect();
    let removed: Vec<Topic> = sent.difference(&desired).cloned().collect();
    let ids = ctx.chrome.worktree_ids.borrow();
    if !added.is_empty() {
        let wired = wire(&added, &ids);
        if !wired.is_empty() {
            match stream.subscribe(&wired) {
                Ok(()) => sent.extend(wireable(&added, &ids)),
                Err(e) => log::debug!("view stream: subscribe: {e}"),
            }
        }
    }
    if !removed.is_empty() {
        let wired = wire(&removed, &ids);
        if !wired.is_empty() {
            match stream.unsubscribe(&wired) {
                Ok(()) => {
                    for topic in &removed {
                        sent.remove(topic);
                    }
                }
                Err(e) => log::debug!("view stream: unsubscribe: {e}"),
            }
        }
    }
    match poke {
        Poke::Sync => {}
        // Subscribing to a topic already held makes the daemon resend its
        // current body; a refresh additionally asks it to rebuild one whose
        // source changes with time (the daemon paces it, and ignores it for the
        // rest).
        Poke::Resubscribe(t) if !added.contains(&t) => {
            let wired = wire(&[t], &ctx.chrome.worktree_ids.borrow());
            log_err("resubscribe", stream.subscribe(&wired));
            log_err("refresh", stream.refresh(&wired));
        }
        Poke::Resubscribe(_) => {}
        Poke::Forget(topic) => {
            // A ViewGone can mean the roster has not registered panel ids
            // yet. Forget it now; the next roster update's Sync will retry.
            sent.remove(&topic);
        }
        Poke::ResubscribeAll => {
            let all: Vec<Topic> = sent.iter().cloned().collect();
            let wired = wire(&all, &ctx.chrome.worktree_ids.borrow());
            log_err("resubscribe", stream.subscribe(&wired));
            log_err("refresh", stream.refresh(&wired));
        }
    }
}

/// The epoch the app orders bodies by, and the wire identity it follows.
///
/// The store keeps the newest `(epoch, rev)` per topic, so the epoch must rise
/// whenever a topic's revisions restart: on each connection greeting (a daemon
/// that restarted) and when a topic's wire `(epoch, incarnation)` changes under
/// one connection (a topic the daemon created again).
#[derive(Default)]
struct Epoch {
    value: u64,
    /// The wire identity last forwarded per topic.
    seen: std::collections::HashMap<TopicId, (u64, u64)>,
}

impl Epoch {
    /// A new connection: everything restarts.
    fn greeted(&mut self) {
        self.value += 1;
        self.seen.clear();
    }

    /// The epoch for a body of `topic` whose wire identity is `ident`.
    fn of(&mut self, topic: &TopicId, ident: (u64, u64)) -> u64 {
        if self
            .seen
            .insert(topic.clone(), ident)
            .is_some_and(|prev| prev != ident)
        {
            self.value += 1;
        }
        self.value
    }
}

/// Forward one view event to the app.
fn forward(ctx: &Rc<Ctx>, stream: &ViewStream, epoch: &mut Epoch, ev: ViewEvent) {
    match ev {
        // A greeting: a new connection, so a new epoch (a restarted daemon
        // restarts its revisions).
        ViewEvent::Hello(_) => epoch.greeted(),
        ViewEvent::Updated(t) => {
            let topic = topic_from_wire_with_paths(&ctx.chrome, &t);
            let cache = stream.cache();
            let Some(data) = cache.get(&t) else { return };
            let body = body_from_wire(data);
            if let ViewData::Worktrees(worktrees) = data {
                *ctx.chrome.worktree_ids.borrow_mut() = worktrees
                    .worktrees
                    .iter()
                    .map(|wt| (wt.path.clone(), wt.id.clone()))
                    .collect();
                ctx.chrome.poke(Poke::Sync);
            }
            if let ViewBody::Sessions(roster) = &body {
                ctx.reconcile(roster);
            }
            let ident = (
                cache.epoch(&t).unwrap_or(0),
                cache.incarnation(&t).unwrap_or(0),
            );
            ctx.sink.send(NetEvent::View {
                topic,
                epoch: epoch.of(&t, ident),
                rev: cache.rev(&t).unwrap_or(0),
                stale: cache.is_stale(&t),
                // Unix ms the persisted body was written; absent for a live one.
                stale_since_ms: cache.stale_since_ms(&t),
                body,
            });
        }
        ViewEvent::Removed(t) => {
            epoch.seen.remove(&t);
            let topic = topic_from_wire_with_paths(&ctx.chrome, &t);
            ctx.sink.send(NetEvent::ViewGone {
                topic: topic.clone(),
            });
            ctx.chrome.poke(Poke::Forget(topic));
        }
        ViewEvent::Reconnecting {
            attempt,
            delay,
            cause,
        } => {
            log::debug!("view stream reconnecting (attempt {attempt}, in {delay:?}): {cause}");
        }
        ViewEvent::Notice { code, message } => {
            ctx.notice(stream_notice(None, code.as_deref(), &message))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_proto::view::{CiRunView, CiView, GitFileView, PrView};

    #[test]
    fn topics_convert_both_ways_and_an_unknown_one_is_kept_by_name() {
        for t in [
            Topic::Sessions,
            Topic::Worktrees,
            Topic::Status,
            Topic::Sidebar,
            Topic::Notifications,
            Topic::Config,
            Topic::Plugins,
            Topic::Calendar {
                year: 2026,
                month: 3,
            },
        ] {
            assert_eq!(topic_from_wire(&topic_to_wire(&t).unwrap()), t);
        }
        assert_eq!(
            topic_from_wire(&TopicId::Unknown("pins".into())),
            Topic::Other("pins".into())
        );
        assert_eq!(topic_from_wire(&TopicId::Weather), Topic::Weather);
        assert_eq!(
            topic_from_wire(&TopicId::Plugins),
            Topic::Plugins,
            "the plugins topic is known, not Other"
        );
        assert_eq!(topic_to_wire(&Topic::Usage), Some(TopicId::Usage));
        assert_eq!(topic_to_wire(&Topic::Config), Some(TopicId::Config));
        assert_eq!(
            topic_to_wire(&Topic::Notifications),
            Some(TopicId::Notifications)
        );
        assert!(
            topic_to_wire(&Topic::Panel {
                worktree: "/w".into(),
                section: PanelSection::Git
            })
            .is_none(),
            "panel topics need the registered id"
        );
        assert!(topic_to_wire(&Topic::Other("x".into())).is_none());
        assert_eq!(
            wire(
                &[Topic::panel("/w")],
                &HashMap::from([(String::from("/w"), String::from("wt_0123456789abcdef"))])
            ),
            [
                TopicId::PanelSection {
                    worktree: "wt_0123456789abcdef".into(),
                    section: WirePanelSection::Git
                },
                TopicId::PanelSection {
                    worktree: "wt_0123456789abcdef".into(),
                    section: WirePanelSection::Pr
                },
                TopicId::PanelSection {
                    worktree: "wt_0123456789abcdef".into(),
                    section: WirePanelSection::Ci
                },
            ]
        );
    }

    #[test]
    fn only_roster_resolved_panel_topics_are_recorded_as_sent() {
        let panel = Topic::Panel {
            worktree: "/repo/feature".into(),
            section: PanelSection::Git,
        };
        let ids = HashMap::new();
        assert!(wireable(std::slice::from_ref(&panel), &ids).is_empty());
        let ids = HashMap::from([("/repo/feature".into(), "wt_0123456789abcdef".into())]);
        assert_eq!(
            wireable(std::slice::from_ref(&panel), &ids),
            BTreeSet::from([panel])
        );
    }

    #[test]
    fn a_panel_body_becomes_the_zones_panel_with_each_section_degrading_alone() {
        let v = PanelView {
            worktree: "/w".into(),
            git: Section::Ready(GitStatusView {
                files: vec![GitFileView {
                    path: "a.rs".into(),
                    code: " M".into(),
                    blob: "b1".into(),
                }],
                truncated: false,
                index_tree: None,
            }),
            pr: Section::Ready(PrView {
                number: 7,
                title: "t".into(),
                state: "OPEN".into(),
                is_draft: true,
                ..Default::default()
            }),
            ci: Section::Unavailable {
                detail: "no network".into(),
            },
            truncated: false,
        };
        let p = panel_from_wire(&v);
        assert_eq!(
            p.git.unwrap(),
            vec![GitFile {
                code: " M".into(),
                path: "a.rs".into(),
                blob: "b1".into()
            }]
        );
        let pr = p.pr.unwrap().unwrap();
        assert_eq!((pr.number, pr.draft), (7, true));
        let e = p.ci.unwrap_err();
        assert_eq!(
            (e.kind, e.detail.as_str()),
            (PanelErrKind::Unavailable, "no network")
        );
        // "nothing here" reads as the poll path's answers did.
        let p = panel_from_wire(&PanelView {
            worktree: "/w".into(),
            ..Default::default()
        });
        assert_eq!(p.git, Ok(vec![]));
        assert_eq!(p.pr, Ok(None));
        assert_eq!(p.ci.unwrap_err().kind, PanelErrKind::NotConfigured);
    }

    #[test]
    fn a_section_state_from_a_newer_daemon_is_unavailable_not_an_error() {
        // (An unknown state that carries a `value` does not decode at all today:
        // see the lane report. One without does.)
        let v: PanelView =
            serde_json::from_str(r#"{"worktree":"/w","git":{"state":"quantum"}}"#).unwrap();
        assert!(matches!(v.git, Section::Unknown));
        let e = panel_from_wire(&v).git.unwrap_err();
        assert_eq!(e.kind, PanelErrKind::Unavailable);
    }

    #[test]
    fn the_epoch_rises_with_a_greeting_and_with_a_topic_created_again() {
        let mut e = Epoch::default();
        e.greeted();
        let first = e.of(&TopicId::Status, (10, 1));
        assert_eq!(
            e.of(&TopicId::Status, (10, 1)),
            first,
            "a continuing chain keeps its epoch"
        );
        assert_eq!(
            e.of(&TopicId::Sessions, (10, 1)),
            first,
            "another topic's first body does not move it"
        );
        let again = e.of(&TopicId::Status, (10, 2));
        assert!(again > first, "a new incarnation restarts the revisions");
        let restarted = e.of(&TopicId::Status, (11, 1));
        assert!(restarted > again, "so does a restarted daemon");
        e.greeted();
        assert!(
            e.of(&TopicId::Status, (11, 1)) > restarted,
            "and a new connection"
        );
    }

    #[test]
    fn ci_runs_use_the_words_the_panel_colours() {
        let v = PanelView {
            ci: Section::Ready(CiView {
                runs: vec![
                    CiRunView {
                        name: "lint".into(),
                        state: CiRunState::Pass,
                        ..Default::default()
                    },
                    CiRunView {
                        title: "test".into(),
                        state: CiRunState::Running,
                        ..Default::default()
                    },
                    CiRunView {
                        id: "9".into(),
                        state: CiRunState::Fail,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let runs = panel_from_wire(&v).ci.unwrap();
        let words: Vec<(&str, &str)> = runs
            .iter()
            .map(|r| (r.name.as_str(), r.state.as_str()))
            .collect();
        assert_eq!(
            words,
            [
                ("lint", "success"),
                ("test", "in_progress"),
                ("9", "failure")
            ]
        );
    }

    #[test]
    fn sidebar_topic_uses_its_typed_body() {
        let t = topic_to_wire(&Topic::Sidebar).expect("the sidebar topic has a wire name");
        assert_eq!(t.wire(), "sidebar");
        assert_eq!(topic_from_wire(&TopicId::parse("sidebar")), Topic::Sidebar);
        let body = ViewData::parse(
            &TopicId::parse("sidebar"),
            br#"{"worktrees":[{"id":"wt_1","path":"/w","dirty":2}],"future":true}"#,
        )
        .expect("the typed sidebar body parses");
        match body_from_wire(&body) {
            ViewBody::Sidebar(d) => assert_eq!(d.get("/w").map(|w| w.dirty), Some(2)),
            other => panic!("{other:?}"),
        }
        // A body of the wrong shape is skipped, not fatal.
        let bad = ViewData::Unknown(serde_json::json!({"worktrees": "nope"}));
        assert_eq!(body_from_wire(&bad), ViewBody::Unknown);
    }

    #[test]
    fn bodies_of_topics_the_gui_does_not_draw_are_unknown() {
        assert_eq!(
            body_from_wire(&ViewData::Unknown(serde_json::json!({"a": 1}))),
            ViewBody::Unknown
        );
    }

    #[test]
    fn the_widget_topics_become_widget_bodies_and_an_empty_weather_is_none() {
        let weather = ViewData::parse(&TopicId::Weather, b"{}").expect("a weather body parses");
        assert_eq!(
            body_from_wire(&weather),
            ViewBody::Weather(None),
            "weather is off: no reading, but a body"
        );
        let metrics = ViewData::parse(&TopicId::Metrics, b"{}").expect("a metrics body parses");
        assert!(matches!(body_from_wire(&metrics), ViewBody::Metrics(m) if m.targets.is_empty()));
        let usage = ViewData::parse(&TopicId::Usage, br#"{"accounts":[{"provider":"claude","windows":[{"label":"5h","used_percent":12.5}]}]}"#).expect("a usage body parses");
        assert!(
            matches!(body_from_wire(&usage), ViewBody::Usage(u) if u.accounts.len() == 1 && u.accounts[0].windows[0].used_percent == 12.5)
        );
        let notifications = ViewData::parse(
            &TopicId::Notifications,
            br#"{"items":[{"id":7,"kind":"warn","title":"Review","body":"ready","worktree":"/w","repo":"r","url":"https://example.com/review","created_at":42,"read":false}],"unread":1,"truncated":false}"#,
        ).expect("notifications body parses");
        assert!(
            matches!(body_from_wire(&notifications), ViewBody::Notifications(v)
            if v.unread == 1 && v.items[0].id == 7 && v.items[0].url.as_deref() == Some("https://example.com/review"))
        );
    }

    #[test]
    fn the_plugins_topic_becomes_segments_and_a_gone_runtime_shows_none() {
        let live = ViewData::parse(
            &TopicId::Plugins,
            br#"{"published":true,"live":true,"segments":[{"plugin":"clock","label":"time","text":"12:04\u001b[31m"},{"plugin":"blank","label":"b","text":"  "},{"plugin":"ci","label":"ci","text":"ci green"}]}"#,
        )
        .expect("a plugins body parses");
        let ViewBody::Plugins(p) = body_from_wire(&live) else {
            panic!("the plugins topic is a body the GUI draws");
        };
        let texts: Vec<_> = p.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            ["12:04[31m", "ci green"],
            "control characters are removed and a blank segment is dropped, in order"
        );
        assert_eq!(p.segments[0].plugin, "clock");
        let gone = ViewData::parse(
            &TopicId::Plugins,
            br#"{"published":true,"live":false,"segments":[{"plugin":"clock","label":"time","text":"12:04"}]}"#,
        )
        .expect("a plugins body parses");
        assert_eq!(
            body_from_wire(&gone),
            ViewBody::Plugins(crate::net::facts::PluginsFacts::default()),
            "a runtime that is gone draws nothing"
        );
    }
}
