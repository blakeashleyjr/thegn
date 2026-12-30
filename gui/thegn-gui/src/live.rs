//! The live driver: [`NetCmd`]s against a real daemon through
//! `thegn_client`, on one thread (the native net thread, or the browser's
//! event loop). Runtime-agnostic apart from [`crate::platform`]'s `spawn`
//! and `sleep`.
//!
//! - **Chrome data comes from [`views::Chrome`].** Against a daemon that
//!   advertises `views.v1` one view stream carries the roster, the worktrees,
//!   the status and the panel being looked at. Against an older one the lists
//!   are poll-on-event: one task follows the observer event feed; a `Sessions`
//!   hint, a `SessionExit`, a `Lagged` gap or a (re)greeting requests a
//!   refresh; a second task coalesces queued requests into one
//!   `worktrees.list` + `sessions.list` round. Either way the app gets the
//!   same [`NetEvent::View`] bodies. Nothing runs on a timer while the daemon
//!   is up and quiet.
//! - **One task per attached pane.** It parses the pane's frames into its
//!   [`PaneTerm`] in batches, publishes each batch for the UI, and reports
//!   [`PaneStatus`]. Re-attaching a pane (observer → interactive) cancels the
//!   old task by dropping its cancel sender; a generation number keeps a stale
//!   task from clearing the new one's slot.
//! - **Nothing typed is lost, and nothing stale is replayed.** Between
//!   `Open`/`Attach` and the end of the attach handshake a pane's input and
//!   resizes are parked in its [`PaneChannel`] and replayed, in order, when
//!   the stream is up. After that the client library owns the queue: it holds
//!   input across a reconnect and drops what is older than three seconds,
//!   once, with one `input_dropped` notice ([`stream_notice`]).
//! - **Every request has a deadline, and the client library enforces it**
//!   ([`calls`]: a [`calls::Budget`] per kind of call, passed as the call's
//!   own timeout). A mutation whose reply is lost comes back as an unknown
//!   outcome and is never repeated; a rate-limited read is repeated after the
//!   advertised delay, with a countdown. A daemon that restarts is reconciled:
//!   panes whose attach failed are re-attached when their session survived, and
//!   reported gone when it did not (`policy::plan_reconcile`).
//! - **Timers exist only while pending**: a synchronized-update expiry, the
//!   resync wait after a `Lagged` gap, the event feed's reconnect backoff.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use futures::future::{self, Either};
use futures::{FutureExt, StreamExt};
use thegn_client::api::{self, ApiRequest};
use thegn_client::platform::{
    AuthVerdict, HEALTHY_AFTER, TokenStanding, classify_auth_failure, jitter_unit, monotonic_ms,
};
use thegn_client::{
    AttachKind, Client, ClientError, EventFrame, FeedFilter, LiveStream, SessionInfo, StreamItem,
    StreamSender,
};
use thegn_proto::control_dto::{
    InfoQuery, OpenSpec, PlacementInspectQuery, SandboxProfileQuery, SessionActivityEvent,
};
use web_time::Instant;

use crate::net::fault::describe;
use crate::net::{
    Affects, DaemonFeatures, Fault, NetCmd, NetEvent, NetSink, OpenKind, PaneChannel, PaneId,
    PaneStatus, PaneTerm, ToolKind,
};
use crate::platform::{sleep, spawn};

mod bindings;
pub mod calls;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod conformance;
mod git;
mod launch;
mod notifications;
mod policy;
mod programs;
mod search;
mod session_actions;
mod sidebar;
mod views;
pub(crate) use views::session_from_wire;
mod widgets;
use policy::{
    Batch, ConnInput, ConnTracker, FailedPane, LagTracker, Verdict, earliest, plan_reconcile,
};
use programs::Program;
pub use programs::Programs;

/// How long a detach may take before the task gives up on it.
const DETACH_TIMEOUT: Duration = Duration::from_secs(2);
/// How long opening a stream (the event feed, the view stream, a pane's attach)
/// may take before it is reported as failed. HTTP calls have no such timer
/// here: the library enforces each call's [`calls::Budget`].
const OPEN_STREAM_TIMEOUT: Duration = Duration::from_secs(15);
/// Event-feed reconnect backoff bounds (only while the daemon is unreachable).
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(10);

struct Slot {
    generation: u64,
    /// The pane's way to the PTY (a parking queue until the attach is up).
    chan: PaneChannel<StreamSender>,
    /// Dropping this cancels the pane's task.
    _cancel: oneshot::Sender<()>,
}

/// What the driver remembers about a pane for as long as it is attached, so a
/// failed attach can be reconciled against the daemon's roster.
struct Rec {
    session: String,
    interactive: bool,
    term: Arc<PaneTerm>,
    rows: u16,
    cols: u16,
    /// The attach ended in a failure and has not been retried or settled.
    failed: bool,
    /// Re-attaches tried since the pane last worked.
    retries: u8,
}

struct Ctx {
    client: Client,
    sink: NetSink,
    slots: RefCell<HashMap<PaneId, Slot>>,
    recs: RefCell<HashMap<PaneId, Rec>>,
    next_gen: Cell<u64>,
    refresh: mpsc::UnboundedSender<()>,
    /// Attach tasks still running (shutdown waits for their detaches).
    active: Cell<usize>,
    /// What a new shell or tool session runs.
    programs: Programs,
    /// Where the sidebar, masthead and panel data come from.
    chrome: views::Chrome,
    /// The daemon's greeting lists `session-program-tui`: it can start the TUI
    /// itself from [`thegn_proto::control_dto::SessionProgram`]. Unset until
    /// the first greeting, which selects the older `argv` launch.
    program_tui: Cell<bool>,
    /// HTTP daemon greeting confirmed keyed mutation support.
    idempotency_v1: Cell<bool>,
    /// The daemon's greeting lists `launch.v1`: it can choose a shell and
    /// an editor itself. `None` while no greeting has said (before the first,
    /// and while the event feed is down: another daemon may come back).
    launch_v1: Cell<Option<bool>>,
    /// Opens waiting for `launch_v1` to be known.
    launch_waiters: RefCell<Vec<oneshot::Sender<bool>>>,
}

/// A stream's open, or a transport error after [`OPEN_STREAM_TIMEOUT`].
async fn open_stream<T>(
    fut: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    timeout(OPEN_STREAM_TIMEOUT, fut).await.unwrap_or_else(|| {
        Err(ClientError::Transport(format!(
            "no answer in {}s",
            OPEN_STREAM_TIMEOUT.as_secs()
        )))
    })
}

impl Ctx {
    /// A greeting said whether the daemon can launch: tell the opens waiting.
    fn set_launch_v1(&self, launch: bool) {
        self.launch_v1.set(Some(launch));
        for waiter in self.launch_waiters.take() {
            // best-effort: that open was cancelled or gave up waiting.
            let _ = waiter.send(launch);
        }
    }

    /// Whether the daemon advertises `launch.v1`, waiting for its greeting when
    /// that is not known yet. An error means nothing was sent.
    async fn daemon_launches(&self) -> Result<bool, ClientError> {
        if let Some(launch) = self.launch_v1.get() {
            return Ok(launch);
        }
        let (tx, rx) = oneshot::channel();
        self.launch_waiters.borrow_mut().push(tx);
        match timeout(OPEN_STREAM_TIMEOUT, rx).await {
            Some(Ok(launch)) => Ok(launch),
            _ => Err(ClientError::Connect(format!(
                "the daemon did not greet within {}s; nothing was opened",
                OPEN_STREAM_TIMEOUT.as_secs()
            ))),
        }
    }

    /// A hint that the lists may have changed. Only the poll path acts on it:
    /// the view stream pushes changes by itself.
    fn request_refresh(&self) {
        if self.chrome.mode() == views::Mode::Stream {
            return;
        }
        // best-effort: the refresh task ends only with the driver.
        let _ = self.refresh.unbounded_send(());
    }

    fn status(&self, pane: PaneId, status: PaneStatus) {
        self.sink.send(NetEvent::PaneStatus { pane, status });
    }

    fn notice(&self, text: String) {
        self.sink.send(NetEvent::Notice(text));
    }

    /// Install a fresh slot for `pane` (cancelling any previous task) and
    /// return its generation and cancel receiver.
    fn claim(&self, pane: PaneId, interactive: bool) -> (u64, oneshot::Receiver<()>) {
        let generation = self.next_gen.get() + 1;
        self.next_gen.set(generation);
        let (tx, rx) = oneshot::channel();
        let old = self.slots.borrow_mut().insert(
            pane,
            Slot {
                generation,
                chan: PaneChannel::new(interactive),
                _cancel: tx,
            },
        );
        if let Some(mut old) = old
            && let Some(n) = old.chan.discard(pane)
        {
            self.notice(n);
        }
        (generation, rx)
    }

    fn release(&self, pane: PaneId, generation: u64) {
        let mut slots = self.slots.borrow_mut();
        if slots.get(&pane).is_some_and(|s| s.generation == generation)
            && let Some(mut s) = slots.remove(&pane)
            && let Some(n) = s.chan.discard(pane)
        {
            self.notice(n);
        }
    }

    fn send_input(&self, pane: PaneId, bytes: Vec<u8>) {
        let note = match self.slots.borrow_mut().get_mut(&pane) {
            Some(slot) => slot.chan.input(pane, bytes),
            None => {
                log::debug!("pane {pane}: not attached; input dropped");
                None
            }
        };
        note.into_iter().for_each(|n| self.notice(n));
    }

    fn send_paste(&self, pane: PaneId, text: String) {
        let note = match self.slots.borrow_mut().get_mut(&pane) {
            Some(slot) => slot.chan.paste(pane, text),
            None => None,
        };
        note.into_iter().for_each(|n| self.notice(n));
    }

    fn send_resize(&self, pane: PaneId, rows: u16, cols: u16) {
        let note = match self.slots.borrow_mut().get_mut(&pane) {
            Some(slot) => slot.chan.resize(pane, rows, cols),
            None => {
                log::debug!("pane {pane}: not attached; resize dropped");
                None
            }
        };
        note.into_iter().for_each(|n| self.notice(n));
    }

    /// The attach is up: install its sender and replay what was parked.
    fn connect(&self, pane: PaneId, generation: u64, tx: StreamSender) {
        let notes = match self.slots.borrow_mut().get_mut(&pane) {
            Some(slot) if slot.generation == generation => slot.chan.connect(pane, tx),
            _ => Vec::new(),
        };
        notes.into_iter().for_each(|n| self.notice(n));
    }

    /// The PTY geometry `pane` last asked for.
    fn wanted_size(&self, pane: PaneId) -> Option<(u16, u16)> {
        self.slots
            .borrow()
            .get(&pane)
            .and_then(|s| s.chan.wanted_size())
    }

    fn record(
        &self,
        pane: PaneId,
        session: &str,
        interactive: bool,
        term: &Arc<PaneTerm>,
        rows: u16,
        cols: u16,
    ) {
        let mut recs = self.recs.borrow_mut();
        let retries = recs
            .get(&pane)
            .filter(|r| r.session == session)
            .map_or(0, |r| r.retries);
        recs.insert(
            pane,
            Rec {
                session: session.to_string(),
                interactive,
                term: term.clone(),
                rows,
                cols,
                failed: false,
                retries,
            },
        );
    }

    fn settle(&self, pane: PaneId, failed: bool) {
        if let Some(r) = self.recs.borrow_mut().get_mut(&pane) {
            r.failed = failed;
            if !failed {
                r.retries = 0;
            }
        }
    }

    /// After a roster refresh: re-attach panes whose attach failed but whose
    /// session lives, report the ones whose session is gone.
    fn reconcile(self: &Rc<Self>, roster: &[SessionInfo]) {
        let failed: Vec<FailedPane> = {
            let slots = self.slots.borrow();
            self.recs
                .borrow()
                .iter()
                .filter(|(p, r)| r.failed && !slots.contains_key(p))
                .map(|(p, r)| FailedPane {
                    pane: *p,
                    session: r.session.clone(),
                    retries: r.retries,
                })
                .collect()
        };
        if failed.is_empty() {
            return;
        }
        let roster: Vec<(String, bool)> = roster
            .iter()
            .map(|s| (s.id.clone(), s.exited_at_ms.is_some()))
            .collect();
        for (pane, verdict) in plan_reconcile(&failed, &roster) {
            match verdict {
                Verdict::Reattach => {
                    let args = {
                        let mut recs = self.recs.borrow_mut();
                        recs.get_mut(&pane).map(|r| {
                            r.retries += 1;
                            r.failed = false;
                            (
                                r.term.clone(),
                                r.session.clone(),
                                r.interactive,
                                r.rows,
                                r.cols,
                            )
                        })
                    };
                    if let Some((term, session, interactive, rows, cols)) = args {
                        log::info!("pane {pane}: re-attaching {session} after a failed attach");
                        let (generation, cancel) = self.claim(pane, interactive);
                        spawn(Box::pin(attach_task(
                            self.clone(),
                            pane,
                            generation,
                            term,
                            session,
                            interactive,
                            rows,
                            cols,
                            cancel,
                        )));
                    }
                }
                Verdict::Gone => {
                    self.recs.borrow_mut().remove(&pane);
                    self.status(
                        pane,
                        PaneStatus::Error(
                            "session no longer on the daemon (it was restarted or ended)".into(),
                        ),
                    );
                }
                Verdict::GiveUp => {}
            }
        }
    }
}

/// What a failed request says about the token, from the daemon's stable error
/// code (see `classify_auth_failure`). The live driver only runs for a token
/// that is already approved, so a plain `unauthorized` is a definite refusal.
fn auth_failure(e: &ClientError) -> Option<AuthVerdict> {
    classify_auth_failure(e, TokenStanding::Approved)
}

/// The event for an auth verdict.
fn auth_event(v: AuthVerdict) -> NetEvent {
    match v {
        AuthVerdict::Rejected => NetEvent::Unauthorized,
        AuthVerdict::AwaitingApproval => NetEvent::AwaitingApproval,
    }
}

/// The status-bar text for a non-fatal refusal the daemon sent on a stream.
/// `code` is the daemon's stable machine-readable code, when it sent one.
fn stream_notice(pane: Option<PaneId>, code: Option<&str>, message: &str) -> String {
    let who = pane.map_or_else(String::new, |p| format!("pane {p}: "));
    match code {
        Some("read_only" | "observer_read_only" | "forbidden") => {
            format!("{who}read-only: input refused")
        }
        // The client library dropped input typed too long before the
        // connection came back: the one place that is decided.
        // The client library held a view body it cannot decode: its own words
        // say what to do (the surface says so too).
        Some("malformed_view") => format!("{who}{message}"),
        Some("input_dropped") => {
            format!(
                "{who}reconnected; {message} (typed more than 3 s before the connection returned)"
            )
        }
        Some("input_unacknowledged") => {
            format!("{who}input sent, but the daemon did not confirm whether it was applied")
        }
        Some(c) => format!("{who}refused ({c}): {message}"),
        None => format!("{who}refused: {message}"),
    }
}

/// The backoff to use after a feed that lived `lived_ms`: back to the minimum
/// only if it stayed up for [`HEALTHY_AFTER`], else unchanged (so a daemon
/// that greets and drops is retried ever more slowly, not at the base rate).
fn settle_backoff(current: Duration, lived_ms: u64) -> Duration {
    if lived_ms >= HEALTHY_AFTER.as_millis() as u64 {
        BACKOFF_MIN
    } else {
        current
    }
}

/// `d` scaled into `[50%, 100%]` by `unit` (a uniform sample in `[0, 1]`), so
/// clients that lost the same daemon do not return in lock step.
fn jittered(d: Duration, unit: f64) -> Duration {
    d.mul_f64(0.5 + 0.5 * unit.clamp(0.0, 1.0))
}

/// `fut`, unless `stop` fires (or its sender is dropped) first.
async fn or_stop<T>(fut: impl Future<Output = T>, stop: &mut oneshot::Receiver<()>) -> Option<T> {
    match future::select(Box::pin(fut), stop).await {
        Either::Left((v, _)) => Some(v),
        Either::Right(_) => None,
    }
}

/// `fut`, or `None` after `d`.
async fn timeout<T>(d: Duration, fut: impl Future<Output = T>) -> Option<T> {
    match future::select(Box::pin(fut), Box::pin(sleep(d))).await {
        Either::Left((v, _)) => Some(v),
        Either::Right(_) => None,
    }
}

/// Let the other tasks on this thread run (one turn of the executor).
async fn yield_now() {
    let mut yielded = false;
    future::poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

/// The argv a shell with no worktree runs (a worktree's shell is the daemon's
/// `shell` launch entry): `$SHELL` where the GUI runs (the
/// unix-socket daemon is on the same host), else `/bin/sh`.
pub fn default_shell() -> Vec<String> {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(s) = std::env::var_os("SHELL").filter(|s| !s.is_empty()) {
        return vec![s.to_string_lossy().into_owned()];
    }
    vec!["/bin/sh".to_string()]
}

/// The argv of a tool opened with no worktree: lazygit by name, the editor from
/// `$EDITOR`. A worktree's tool is a launch entry (see `launch::open_tool`).
fn tool_argv(tool: ToolKind) -> Vec<String> {
    match tool {
        ToolKind::Lazygit => vec!["lazygit".to_string()],
        ToolKind::Yazi => vec!["yazi".to_string()],
        ToolKind::Editor => {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(e) = std::env::var_os("EDITOR").filter(|e| !e.is_empty()) {
                return vec![e.to_string_lossy().into_owned()];
            }
            vec!["vi".to_string()]
        }
    }
}

/// Run the live driver until [`NetCmd::Shutdown`] (or the command channel
/// closes).
pub async fn run(
    client: Client,
    mut cmds: mpsc::UnboundedReceiver<NetCmd>,
    sink: NetSink,
    programs: Programs,
) {
    let (refresh_tx, refresh_rx) = mpsc::unbounded();
    let ctx = Rc::new(Ctx {
        client,
        sink: sink.clone(),
        slots: RefCell::new(HashMap::new()),
        recs: RefCell::new(HashMap::new()),
        next_gen: Cell::new(0),
        refresh: refresh_tx,
        active: Cell::new(0),
        programs,
        chrome: views::Chrome::new(),
        program_tui: Cell::new(false),
        idempotency_v1: Cell::new(false),
        launch_v1: Cell::new(None),
        launch_waiters: RefCell::new(Vec::new()),
    });
    spawn(Box::pin(refresh_loop(ctx.clone(), refresh_rx)));
    let (stop_events, events_stop) = oneshot::channel();
    spawn(Box::pin(events_loop(ctx.clone(), events_stop)));

    while let Some(cmd) = cmds.next().await {
        match cmd {
            NetCmd::Refresh => ctx.chrome.refresh(&ctx),
            NetCmd::Subscribe(topic) => ctx.chrome.subscribe(&ctx, topic),
            NetCmd::Unsubscribe(topic) => ctx.chrome.unsubscribe(&topic),
            NetCmd::Attach {
                pane,
                term,
                session,
                interactive,
                rows,
                cols,
            } => {
                let (generation, cancel) = ctx.claim(pane, interactive);
                spawn(Box::pin(attach_task(
                    ctx.clone(),
                    pane,
                    generation,
                    term,
                    session,
                    interactive,
                    rows,
                    cols,
                    cancel,
                )));
            }
            NetCmd::Open {
                pane,
                term,
                worktree,
                rows,
                cols,
                kind,
            } => {
                let (generation, cancel) = ctx.claim(pane, true);
                spawn(Box::pin(open_task(
                    ctx.clone(),
                    pane,
                    generation,
                    term,
                    worktree,
                    rows,
                    cols,
                    kind,
                    cancel,
                )));
            }
            NetCmd::Detach { pane } => {
                ctx.slots.borrow_mut().remove(&pane);
                ctx.recs.borrow_mut().remove(&pane);
            }
            NetCmd::Input { pane, bytes } => ctx.send_input(pane, bytes),
            NetCmd::Paste { pane, text } => ctx.send_paste(pane, text),
            NetCmd::Resize { pane, rows, cols } => ctx.send_resize(pane, rows, cols),
            NetCmd::Kill { session } => {
                let ctx = ctx.clone();
                spawn(Box::pin(async move {
                    let request = api::sessions_kill(&session, &());
                    let killed = calls::once_typed(&ctx, request, calls::Budget::Quick).await;
                    if let Err(e) = &killed {
                        calls::announce_unknown(&ctx, e, Affects::Sessions, "kill session");
                    }
                    match killed {
                        Ok(_) => {}
                        // It is already gone (ended, or never there): that is
                        // what was asked for, so a second kill is not an error.
                        Err(e) if Fault::of(&e) == Fault::Gone => {}
                        Err(ClientError::Http { status: 404, .. }) => {}
                        Err(e) => ctx.notice(format!("kill {session}: {}", describe(&e))),
                    }
                    ctx.request_refresh();
                }));
            }
            NetCmd::SessionAction(action) => {
                spawn(Box::pin(session_actions::invoke(ctx.clone(), action)));
            }
            NetCmd::NotificationRead { id, req } => {
                spawn(Box::pin(notifications::mark_read(ctx.clone(), id, req)));
            }
            NetCmd::NotificationReadAll { req } => {
                spawn(Box::pin(notifications::mark_all_read(ctx.clone(), req)));
            }
            NetCmd::Sidebar(op) => sidebar::run(&ctx, op),
            // Each git and review request is its own task: a slow operation
            // never holds up a pane's keystrokes or resizes. The reply echoes
            // the request's number (see `crate::app::reqs`).
            NetCmd::GitDiffList {
                worktree,
                offset,
                req,
            } => spawn(Box::pin(git::diff_list(ctx.clone(), worktree, offset, req))),
            NetCmd::GitDiffListAgainst {
                worktree,
                against,
                offset,
                req,
            } => spawn(Box::pin(git::diff_list_against(
                ctx.clone(),
                worktree,
                against,
                offset,
                req,
            ))),
            NetCmd::GitDiffFile {
                worktree,
                path,
                offset,
                req,
            } => spawn(Box::pin(git::diff_file(
                ctx.clone(),
                worktree,
                path,
                offset,
                req,
            ))),
            NetCmd::GitDiffFileAgainst {
                worktree,
                path,
                against,
                offset,
                req,
            } => spawn(Box::pin(git::diff_file_against(
                ctx.clone(),
                worktree,
                path,
                against,
                offset,
                req,
            ))),
            NetCmd::GitStage {
                worktree,
                paths,
                staged,
                req,
            } => spawn(Box::pin(git::stage(
                ctx.clone(),
                worktree,
                paths,
                staged,
                req,
            ))),
            NetCmd::GitStageLines {
                worktree,
                path,
                target,
                diff_id,
                hunks,
                req,
            } => spawn(Box::pin(git::stage_lines(
                ctx.clone(),
                worktree,
                path,
                target,
                diff_id,
                hunks,
                req,
            ))),
            NetCmd::GitUnstage {
                worktree,
                paths,
                all,
                req,
            } => spawn(Box::pin(git::unstage(
                ctx.clone(),
                worktree,
                paths,
                all,
                req,
            ))),
            NetCmd::GitDiscard {
                worktree,
                files,
                req,
            } => spawn(Box::pin(git::discard(ctx.clone(), worktree, files, req))),
            NetCmd::CiRerun {
                worktree,
                run_id,
                scope,
                req,
            } => spawn(Box::pin(git::ci_rerun(
                ctx.clone(),
                worktree,
                run_id,
                scope,
                req,
            ))),
            NetCmd::CiCancel {
                worktree,
                run_id,
                req,
            } => spawn(Box::pin(git::ci_cancel(ctx.clone(), worktree, run_id, req))),
            NetCmd::CiTrigger {
                worktree,
                workflow,
                inputs,
                req,
            } => spawn(Box::pin(git::ci_trigger(
                ctx.clone(),
                worktree,
                workflow,
                inputs,
                req,
            ))),
            NetCmd::GitCommit {
                worktree,
                message,
                expected_index_tree,
                req,
            } => spawn(Box::pin(git::commit(
                ctx.clone(),
                worktree,
                message,
                expected_index_tree,
                req,
            ))),
            NetCmd::GitSync { worktree, op, req } => {
                spawn(Box::pin(git::sync(ctx.clone(), worktree, op, req)))
            }
            NetCmd::ReviewFetch {
                surface,
                worktree,
                req,
            } => spawn(Box::pin(git::review_fetch(
                ctx.clone(),
                surface,
                worktree,
                req,
            ))),
            NetCmd::BindingsList { worktree, req } => {
                spawn(Box::pin(bindings::list(ctx.clone(), worktree, req)))
            }
            NetCmd::BindingsSet { body, req } => {
                spawn(Box::pin(bindings::set(ctx.clone(), body, req)))
            }
            NetCmd::ConnectionAct { body, req } => {
                spawn(Box::pin(bindings::act(ctx.clone(), body, req)))
            }
            NetCmd::ReviewLogs {
                worktree,
                run,
                job,
                req,
            } => spawn(Box::pin(git::review_logs(
                ctx.clone(),
                worktree,
                run,
                job,
                req,
            ))),
            NetCmd::SearchQuery { body, generation } => {
                spawn(Box::pin(search::query(ctx.clone(), body, generation)));
            }
            NetCmd::SearchReplace { body, generation } => {
                spawn(Box::pin(search::replace(ctx.clone(), body, generation)));
            }
            NetCmd::LaunchCatalog { generation } => {
                spawn(Box::pin(launch::catalog(ctx.clone(), generation)));
            }
            NetCmd::LaunchOpen { body, generation } => {
                spawn(Box::pin(launch::open(ctx.clone(), body, generation)));
            }
            NetCmd::OpenDrawer {
                token,
                worktree,
                rows,
                cols,
                tool,
            } => spawn(Box::pin(open_drawer(
                ctx.clone(),
                token,
                worktree,
                rows,
                cols,
                tool,
            ))),
            NetCmd::ReadSandboxProfile { req, worktree } => {
                spawn(Box::pin(read_sandbox_profile(ctx.clone(), req, worktree)))
            }
            NetCmd::ReadInfo { req, worktree } => {
                spawn(Box::pin(read_info(ctx.clone(), req, worktree)))
            }
            NetCmd::ReadPlacementInspect { req, worktree } => {
                spawn(Box::pin(read_placement_inspect(ctx.clone(), req, worktree)))
            }
            NetCmd::Shutdown => break,
        }
    }
    // Cancel every attach; each task detaches before it ends. Bounded wait.
    ctx.slots.borrow_mut().clear();
    ctx.recs.borrow_mut().clear();
    ctx.chrome.stop();
    drop(stop_events);
    for _ in 0..40 {
        if ctx.active.get() == 0 {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
}

async fn refresh_loop(ctx: Rc<Ctx>, mut rx: mpsc::UnboundedReceiver<()>) {
    while rx.next().await.is_some() {
        // Coalesce: every request queued so far is answered by this round.
        while rx.try_recv().is_ok() {}
        views::poll_lists(&ctx).await;
    }
}

async fn events_loop(ctx: Rc<Ctx>, mut stop: oneshot::Receiver<()>) {
    let filter = FeedFilter {
        kinds: None,
        session: None,
        signal_lag: true,
    };
    let mut backoff = BACKOFF_MIN;
    let mut conn = ConnTracker::default();
    let send = |evs: Vec<NetEvent>| evs.into_iter().for_each(|e| ctx.sink.send(e));
    send(conn.observe(ConnInput::Opening));
    loop {
        let Some(opened) = or_stop(request_open(&ctx, &filter), &mut stop).await else {
            return;
        };
        let mut stream = match opened {
            Ok(s) => s,
            Err(e) => {
                // A daemon speaking another protocol will say the same thing
                // again: look again slowly, a restart may upgrade it.
                if matches!(e, ClientError::VersionMismatch { .. }) {
                    backoff = BACKOFF_MAX;
                }
                // The daemon's own "come back in" wins over a shorter backoff.
                if let Fault::RateLimited { retry_after } = Fault::of(&e) {
                    backoff = backoff.max(retry_after);
                }
                send(conn.observe(ConnInput::OpenFailed {
                    error: &e,
                    retry_in: backoff,
                }));
                if conn.rejected() || or_stop(sleep(backoff), &mut stop).await.is_none() {
                    return;
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
        };
        // Opening a stream proves nothing (a peer can greet and drop): the
        // backoff resets only if this one lives long enough, below.
        let opened_at = monotonic_ms();
        loop {
            let Some(item) = or_stop(stream.next(), &mut stop).await else {
                return;
            };
            match item {
                Ok(Some(StreamItem::Frame(frame))) => match frame {
                    EventFrame::Hello(h) => {
                        send(conn.observe(ConnInput::Greeted));
                        ctx.program_tui.set(
                            h.features
                                .iter()
                                .any(|f| f == crate::app::tui_mode::SESSION_PROGRAM_TUI),
                        );
                        ctx.idempotency_v1
                            .set(h.supports(thegn_proto::features::FEATURE_IDEMPOTENCY_V1));
                        ctx.sink
                            .send(NetEvent::Features(DaemonFeatures::from_hello(&h.features)));
                        let launch = h.supports(thegn_proto::features::FEATURE_LAUNCH_V1);
                        ctx.set_launch_v1(launch);
                        ctx.sink.send(NetEvent::LaunchFeature(launch));
                        ctx.sink.send(NetEvent::Hello { server: h.server });
                        // Events in a reconnect gap are lost: the chrome feed
                        // re-lists (poll) or follows its own greeting (stream).
                        ctx.chrome.on_hello(&ctx, &h.features);
                    }
                    EventFrame::Sessions
                    | EventFrame::SessionExit { .. }
                    | EventFrame::Lagged { .. } => {
                        ctx.request_refresh();
                    }
                    EventFrame::Activity { json } => {
                        match serde_json::from_str::<SessionActivityEvent>(&json) {
                            Ok(a) => ctx.sink.send(NetEvent::Activity {
                                session: a.session,
                                state: a.state,
                            }),
                            Err(e) => log::debug!("activity payload: {e}"),
                        }
                    }
                    _ => {}
                },
                Ok(Some(StreamItem::Reconnecting {
                    attempt,
                    delay,
                    cause,
                })) => {
                    ctx.launch_v1.set(None);
                    send(conn.observe(ConnInput::Reconnecting {
                        attempt,
                        retry_in: delay,
                        cause: &cause,
                    }));
                }
                // A refusal of one message on a healthy feed: say so, keep going.
                Ok(Some(StreamItem::Notice { code, message })) => {
                    ctx.notice(stream_notice(None, code.as_deref(), &message));
                }
                Ok(None) => break,
                Err(e) => {
                    send(conn.observe(ConnInput::Ended {
                        error: &e,
                        retry_in: backoff,
                    }));
                    break;
                }
            }
        }
        ctx.launch_v1.set(None);
        if conn.rejected() {
            return;
        }
        backoff = settle_backoff(backoff, monotonic_ms().saturating_sub(opened_at));
        if or_stop(sleep(jittered(backoff, jitter_unit())), &mut stop)
            .await
            .is_none()
        {
            return;
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

async fn request_open(ctx: &Ctx, filter: &FeedFilter) -> Result<LiveStream, ClientError> {
    open_stream(ctx.client.subscribe_events(filter)).await
}

/// Counts a running attach task for the shutdown wait.
struct Active(Rc<Ctx>);
impl Active {
    fn new(ctx: &Rc<Ctx>) -> Self {
        ctx.active.set(ctx.active.get() + 1);
        Self(ctx.clone())
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.set(self.0.active.get().saturating_sub(1));
    }
}

#[allow(clippy::too_many_arguments)]
async fn open_task(
    ctx: Rc<Ctx>,
    pane: PaneId,
    generation: u64,
    term: Arc<PaneTerm>,
    worktree: Option<String>,
    rows: u16,
    cols: u16,
    kind: OpenKind,
    mut cancel: oneshot::Receiver<()>,
) {
    ctx.status(pane, PaneStatus::Connecting);
    let opening = async {
        if matches!(kind, OpenKind::Tui) {
            let spec = crate::app::tui_mode::launch_spec(rows, cols, ctx.program_tui.get());
            return open_session(&ctx, &spec)
                .await
                .map(|info| info.id)
                .map_err(|e| describe(&e));
        }
        if worktree.is_some() {
            return launch::open_pane(&ctx, kind, worktree, rows, cols).await;
        }
        let what = match kind {
            OpenKind::Shell => Program::Shell,
            OpenKind::Tool(tool) => Program::Tool(tool),
            OpenKind::Tui => unreachable!("handled above"),
        };
        programs::open(&ctx, what, None, rows, cols)
            .await
            .map_err(|e| describe(&e))
    };
    let opened = match or_stop(opening, &mut cancel).await {
        None => return,
        Some(r) => r,
    };
    match opened {
        Ok(session) => {
            ctx.sink.send(NetEvent::PaneSession {
                pane,
                session: session.clone(),
            });
            ctx.request_refresh();
            attach_body(
                &ctx,
                pane,
                generation,
                &term,
                &session,
                true,
                rows,
                cols,
                &mut cancel,
            )
            .await;
        }
        Err(why) => {
            // A lost reply may still have started the session: the app has
            // been told to re-read the roster, and the pane says so; nothing
            // opens a second one.
            ctx.status(pane, PaneStatus::Error(format!("open: {why}")));
            ctx.release(pane, generation);
        }
    }
}

/// Open the drawer's program. The call is never raced against a cancel: a
/// session the daemon started is always reported (with the launch's token), so
/// the app can end it when the launch is no longer wanted. Opening is not
/// repeated; a lost reply is announced like any other.
async fn open_drawer(
    ctx: Rc<Ctx>,
    token: u64,
    worktree: String,
    rows: u16,
    cols: u16,
    tool: ToolKind,
) {
    let result = launch::open_tool(&ctx, tool, worktree, rows, cols).await;
    if result.is_ok() {
        ctx.request_refresh();
    }
    ctx.sink.send(NetEvent::DrawerOpened { token, result });
}

/// `GET /v1/worktrees/sandbox-profile`: the worktree's pinned profile.
async fn read_sandbox_profile(ctx: Rc<Ctx>, req: u64, worktree: String) {
    let request = api::worktrees_sandbox_profile(&SandboxProfileQuery {
        worktree: worktree.clone(),
    });
    let result = calls::read_typed(&ctx, "isolation profile", request, calls::Budget::Read)
        .await
        .map(|reply| reply.profile)
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::SandboxProfileRead {
        req,
        worktree,
        result,
    });
}

/// `GET /v1/info`: the worktree's Info report, as the daemon answered it.
async fn read_info(ctx: Rc<Ctx>, req: u64, worktree: String) {
    let request = api::info_get(&InfoQuery {
        workspace: None,
        worktree: Some(worktree.clone()),
    })
    .map(ApiRequest::untyped);
    let result = calls::read_typed(&ctx, "info report", request, calls::Budget::Read)
        .await
        .map_err(|e| describe(&e));
    ctx.sink.send(NetEvent::InfoRead {
        req,
        worktree,
        result,
    });
}

/// `POST /v1/placement/inspect`: plan computation and trace lookup are read-only.
async fn read_placement_inspect(ctx: Rc<Ctx>, req: u64, worktree: String) {
    let request = api::placement_inspect(&PlacementInspectQuery {
        worktree: worktree.clone(),
    });
    let result = calls::read_typed(&ctx, "placement inspection", request, calls::Budget::Read)
        .await
        .map_err(|error| describe(&error));
    ctx.sink.send(NetEvent::PlacementInspectRead {
        req,
        worktree,
        result,
    });
}

/// `POST /v1/sessions` under the slow budget: opening starts a process.
async fn open_session(ctx: &Ctx, spec: &OpenSpec) -> Result<SessionInfo, ClientError> {
    // The roster row is read leniently here; the send path has already refused
    // an open the daemon did not acknowledge.
    let request = api::sessions_open(spec).map(ApiRequest::untyped);
    calls::once_typed(ctx, request, calls::Budget::Slow)
        .await
        .and_then(|reply| {
            serde_json::from_value::<SessionInfo>(reply)
                .map_err(|e| ClientError::InvalidResponse(format!("sessions.open: {e}")))
        })
        .inspect_err(|e| calls::announce_unknown(ctx, e, Affects::Sessions, "open session"))
}

#[allow(clippy::too_many_arguments)]
async fn attach_task(
    ctx: Rc<Ctx>,
    pane: PaneId,
    generation: u64,
    term: Arc<PaneTerm>,
    session: String,
    interactive: bool,
    rows: u16,
    cols: u16,
    mut cancel: oneshot::Receiver<()>,
) {
    attach_body(
        &ctx,
        pane,
        generation,
        &term,
        &session,
        interactive,
        rows,
        cols,
        &mut cancel,
    )
    .await;
}

/// How a pane's stream ended.
enum Outcome {
    /// Re-attached or detached by the app: not a failure.
    Cancelled,
    /// The session exited, or the stream closed cleanly.
    Ended,
    /// It failed; the reason for the pane header.
    Failed(String),
}

/// One wait for the next stream item, or for the pane's own deadline.
enum Wait {
    Item(Result<Option<StreamItem>, ClientError>),
    /// The synchronized-update or resync deadline passed.
    Timer,
}

/// The next item, the earlier of the pane's two deadlines (a synchronized
/// update's expiry, the resync wait), or `None` when cancelled.
async fn wait_item(
    stream: &mut LiveStream,
    term: &PaneTerm,
    lag: Option<Instant>,
    cancel: &mut oneshot::Receiver<()>,
) -> Option<Wait> {
    match earliest(term.sync_deadline(), lag) {
        None => or_stop(stream.next(), cancel).await.map(Wait::Item),
        Some(d) => {
            let left = d.saturating_duration_since(Instant::now());
            Some(match or_stop(timeout(left, stream.next()), cancel).await? {
                Some(item) => Wait::Item(item),
                None => Wait::Timer,
            })
        }
    }
}

/// One pane's frame handling, separated from the waiting so it reads as a
/// state machine.
struct PaneRun<'a> {
    ctx: &'a Rc<Ctx>,
    pane: PaneId,
    term: &'a Arc<PaneTerm>,
    /// The next snapshot is the first of this attach (replace everything);
    /// later ones (a resync, a reconnect) keep scrollback.
    first: bool,
    lag: LagTracker,
    exited: bool,
    batch: Batch,
}

impl PaneRun<'_> {
    /// Apply one item. `Some` ends the stream.
    fn handle(&mut self, item: Result<Option<StreamItem>, ClientError>) -> Option<Outcome> {
        let (ctx, pane) = (self.ctx, self.pane);
        match item {
            Ok(Some(StreamItem::Frame(frame))) => match frame {
                // After a reconnect the client delivers a fresh greeting.
                EventFrame::Hello(_) => {}
                EventFrame::PaneSnapshot {
                    cols, rows, bytes, ..
                } => {
                    if self.first {
                        self.term.reset(rows, cols, &bytes);
                        self.first = false;
                    } else {
                        self.term.resync(rows, cols, &bytes);
                    }
                    // The snapshot shows the size the attach was opened at; a
                    // resize asked for since is already on its way to the PTY.
                    if let Some((r, c)) = ctx.wanted_size(pane)
                        && (r, c) != (rows, cols)
                    {
                        self.term.resize(r, c);
                    }
                    self.batch.add(bytes.len());
                    if let Some(n) = self.lag.on_snapshot(pane) {
                        ctx.notice(n);
                    }
                    ctx.settle(pane, false);
                    ctx.status(pane, PaneStatus::Attached { cols, rows });
                }
                EventFrame::PaneDelta { bytes, .. } => {
                    self.term.feed(&bytes);
                    self.batch.add(bytes.len());
                }
                EventFrame::SessionExit { code, .. } => {
                    self.exited = true;
                    ctx.status(pane, PaneStatus::Exited(code));
                    ctx.request_refresh();
                }
                // The client already dropped the deltas the daemon is about to
                // replace; the fresh snapshot follows and is applied above.
                EventFrame::Lagged { missed } => {
                    ctx.notice(self.lag.on_lagged(pane, missed, Instant::now()))
                }
                _ => {}
            },
            Ok(Some(StreamItem::Reconnecting { cause, .. })) => {
                ctx.status(pane, PaneStatus::Reconnecting(cause.to_string()));
            }
            // The daemon refused one message (an observer's input, say): a
            // brief notice, never a failure of the pane. The stream stays up.
            Ok(Some(StreamItem::Notice { code, message })) => {
                ctx.notice(stream_notice(Some(pane), code.as_deref(), &message));
            }
            Ok(None) => {
                return Some(if self.exited {
                    Outcome::Ended
                } else {
                    Outcome::Failed("stream ended".into())
                });
            }
            Err(e) => return Some(Outcome::Failed(e.to_string())),
        }
        None
    }

    /// Publish what the batch parsed for the UI and wake it.
    fn publish(&mut self) {
        if !self.batch.is_empty() {
            self.ctx.sink.pane_output(self.pane, self.term);
        }
        self.batch.clear();
    }
}

#[allow(clippy::too_many_arguments)]
async fn attach_body(
    ctx: &Rc<Ctx>,
    pane: PaneId,
    generation: u64,
    term: &Arc<PaneTerm>,
    session: &str,
    interactive: bool,
    rows: u16,
    cols: u16,
    cancel: &mut oneshot::Receiver<()>,
) {
    let _active = Active::new(ctx);
    ctx.record(pane, session, interactive, term, rows, cols);
    ctx.status(pane, PaneStatus::Connecting);
    let kind = if interactive {
        AttachKind::Interactive
    } else {
        AttachKind::Observer
    };
    let mut stream = match or_stop(
        open_stream(ctx.client.attach(session, kind, rows, cols)),
        cancel,
    )
    .await
    {
        None => return,
        Some(Ok(s)) => s,
        Some(Err(e)) => {
            ctx.status(pane, PaneStatus::Error(format!("attach: {}", describe(&e))));
            ctx.settle(pane, true);
            ctx.release(pane, generation);
            ctx.chrome.resync_roster(ctx);
            return;
        }
    };
    if interactive {
        // Replays the input and the latest resize parked while attaching.
        ctx.connect(pane, generation, stream.sender());
    }
    let mut run = PaneRun {
        ctx,
        pane,
        term,
        first: true,
        lag: LagTracker::default(),
        exited: false,
        batch: Batch::default(),
    };
    let outcome = 'pane: loop {
        let Some(wait) = wait_item(&mut stream, term, run.lag.deadline(), cancel).await else {
            break 'pane Outcome::Cancelled;
        };
        match wait {
            Wait::Timer => {
                if run.lag.deadline().is_some_and(|d| d <= Instant::now()) {
                    break 'pane Outcome::Failed("no resnapshot after a gap in the output".into());
                }
                if term.poll_sync_timeout() {
                    ctx.sink.pane_output(pane, term);
                }
            }
            Wait::Item(item) => {
                if let Some(o) = run.handle(item) {
                    break 'pane o;
                }
                // Parse whatever is already buffered before publishing: one
                // snapshot copy per burst, not per frame.
                while !run.batch.full()
                    && let Some(next) = stream.next().now_or_never()
                {
                    if let Some(o) = run.handle(next) {
                        run.publish();
                        break 'pane o;
                    }
                }
                let flooded = run.batch.full();
                run.publish();
                if flooded {
                    yield_now().await;
                }
            }
        }
    };
    run.publish();
    match outcome {
        Outcome::Ended | Outcome::Cancelled => {}
        Outcome::Failed(reason) => {
            ctx.status(pane, PaneStatus::Error(reason));
            ctx.settle(pane, true);
            ctx.chrome.resync_roster(ctx);
        }
    }
    ctx.release(pane, generation);
    if timeout(DETACH_TIMEOUT, stream.detach()).await.is_none() {
        log::debug!("pane {pane}: detach timed out");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_refusal_becomes_a_brief_notice() {
        assert_eq!(
            stream_notice(Some(3), Some("read_only"), "observer"),
            "pane 3: read-only: input refused"
        );
        assert_eq!(
            stream_notice(Some(3), Some("quota"), "too big"),
            "pane 3: refused (quota): too big"
        );
        assert_eq!(stream_notice(None, None, "nope"), "refused: nope");
        let dropped = stream_notice(
            Some(2),
            Some("input_dropped"),
            "dropped 7 stale queued input message(s)",
        );
        assert!(
            dropped.starts_with("pane 2: reconnected") && dropped.contains("dropped 7 stale"),
            "{dropped}"
        );
        assert_eq!(
            stream_notice(Some(2), Some("input_unacknowledged"), "expired"),
            "pane 2: input sent, but the daemon did not confirm whether it was applied"
        );
        assert_eq!(
            stream_notice(
                None,
                Some("malformed_view"),
                "View sidebar could not be read; this view needs a newer app."
            ),
            "View sidebar could not be read; this view needs a newer app."
        );
    }

    #[test]
    fn a_feed_that_greets_then_drops_never_earns_the_minimum_backoff() {
        let mut backoff = BACKOFF_MIN;
        let mut seen = Vec::new();
        for _ in 0..8 {
            // Lived 50 ms: not healthy.
            backoff = settle_backoff(backoff, 50);
            seen.push(backoff);
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
        assert_eq!(seen[0], BACKOFF_MIN);
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
        assert_eq!(*seen.last().unwrap(), BACKOFF_MAX);
    }

    #[test]
    fn a_feed_that_stayed_up_resets_the_backoff() {
        let healthy = HEALTHY_AFTER.as_millis() as u64;
        assert_eq!(settle_backoff(BACKOFF_MAX, healthy), BACKOFF_MIN);
        assert_eq!(settle_backoff(BACKOFF_MAX, healthy - 1), BACKOFF_MAX);
    }

    #[test]
    fn jitter_stays_between_half_and_the_full_delay() {
        let d = Duration::from_secs(10);
        assert_eq!(jittered(d, 1.0), d);
        assert_eq!(jittered(d, 0.0), d / 2);
        for u in [-1.0, 0.3, 0.99, 5.0] {
            let j = jittered(d, u);
            assert!(j >= d / 2 && j <= d, "{u}: {j:?}");
        }
    }

    #[test]
    fn only_a_definite_unauthorized_is_a_rejection() {
        let http = |status, code: Option<&str>| ClientError::Http {
            status,
            code: code.map(str::to_owned),
            message: String::new(),
        };
        assert_eq!(
            auth_failure(&http(401, Some("unauthorized"))),
            Some(AuthVerdict::Rejected)
        );
        assert_eq!(
            auth_failure(&http(401, Some("pending_approval"))),
            Some(AuthVerdict::AwaitingApproval)
        );
        assert_eq!(
            auth_failure(&http(401, None)),
            None,
            "a proxy's 401 must not discard the token"
        );
        assert_eq!(auth_failure(&ClientError::Transport("x".into())), None);
        assert!(matches!(
            auth_event(AuthVerdict::Rejected),
            NetEvent::Unauthorized
        ));
        assert!(matches!(
            auth_event(AuthVerdict::AwaitingApproval),
            NetEvent::AwaitingApproval
        ));
    }
}
