//! One scripted scenario, two drivers.
//!
//! The demo driver exists so the whole UI can run anywhere; it is only worth
//! having if it behaves like the real one. This runs the same sequence of
//! [`NetCmd`]s against `demo::run` and against `live::run` over a scripted
//! transport (an in-memory daemon speaking the control API and the attach
//! stream), and requires that both:
//!
//! - announce worktrees and sessions (as view bodies, whichever way the live
//!   driver got them: the daemon's view stream, or the poll path against a
//!   daemon that predates it);
//! - resolve an `Open` to a session and attach it, **with the input typed and
//!   the resize sent before the attach finished arriving as typed and
//!   sized** (nothing parked is lost);
//! - never deliver input to an observer;
//! - answer a `Refresh` with a fresh roster;
//! - stop feeding a detached pane.
//!
//! and finally that the order of the milestones is the same.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc;
use thegn_client::{
    BoxFuture, Client, ClientError, EventFrame, Hello, HttpRequest, HttpResponse, PROTO_VERSION,
    SessionInfo, Transport, WsConnection, WsIncoming, WsOutgoing,
};
use thegn_proto::view::{
    CiView, GitFileView, GitStatusView, PanelSection, PanelView, PrView, Section, SessionsView,
    SidebarView, SidebarWorktreeView, StatusView, TopicId, ViewCommand, WeatherReading,
    WeatherView, WorktreesView,
};
use thegn_term::emulator::PaneEmulator;
use thegn_ui_core::Waker;

use crate::net::PanelSection as NetSection;
use crate::net::{NetCmd, NetEvent, NetSink, OpenKind, PaneStatus, PaneTerm, Topic, ViewBody};
use crate::{demo, live};

// ---- the scripted daemon ------------------------------------------------

#[derive(Default)]
struct State {
    sessions: Vec<SessionInfo>,
    opened: u32,
    /// Input bytes that reached an interactive attach.
    inputs: Vec<u8>,
    /// Input that reached an observer attach (must stay empty).
    observer_inputs: Vec<u8>,
    resizes: Vec<(u16, u16)>,
    /// Attach geometries as the daemon saw them in the URL.
    attaches: Vec<(String, u16, u16, bool)>,
    /// The server side of every attach connection, to inject frames into.
    attach_txs: Vec<mpsc::UnboundedSender<WsIncoming>>,
    /// Advertise `views.v1`: a daemon that has the view stream.
    views: bool,
    /// Advertise the typed sidebar topic independently of the base stream.
    sidebar: bool,
    /// Refuse the view socket although it is advertised (a proxy that drops
    /// the upgrade).
    views_refused: bool,
    /// How many times a client opened the view socket.
    view_attempts: u32,
    /// The server side of the view connection.
    view_tx: Option<mpsc::UnboundedSender<WsIncoming>>,
    /// What the view connection subscribed to.
    view_topics: BTreeSet<String>,
    /// Each topic's current revision.
    view_revs: HashMap<String, u64>,
    git_calls: Vec<String>,
    launch_requests: Vec<thegn_proto::control_dto::LaunchOpenReq>,
    /// The argv of every `sessions.open`, in order.
    open_argvs: Vec<Vec<String>>,
    /// Advertise `launch.v1`.
    launch: bool,
    /// Advertise `idempotency.v1`.
    idempotency: bool,
    /// Hold every event feed for this long before greeting it.
    feed_delay: Duration,
    /// The server side of the latest event feed.
    feed_tx: Option<mpsc::UnboundedSender<WsIncoming>>,
    /// The `[[tools]]` names the daemon's launch catalog has.
    catalog_tools: BTreeSet<String>,
    /// Answer `launch.open` with a session the roster never lists.
    unlisted_launches: bool,
    /// Every raw `sessions.open` body, as sent.
    raw_opens: Vec<thegn_proto::control_dto::OpenSpec>,
    /// One scripted answer per matching request, consumed in order.
    faults: Vec<Fault>,
    /// Every HTTP request seen: method, route, and the deadline the client
    /// asked the transport to enforce.
    requests: Vec<(String, String, Option<Duration>)>,
    /// Answer the view socket's open with this status (HTTP 429, say) this
    /// many more times before accepting it.
    views_busy: Option<(u16, u32)>,
    /// Topics whose snapshots are a body this build cannot decode.
    malformed: BTreeSet<String>,
    /// Make the PR panel section unavailable for the scenario that exercises
    /// propagation of real panel errors through the view stream.
    pr_unavailable: bool,
    /// How many times each topic was subscribed (initial and retries).
    subscribes: HashMap<String, u32>,
    /// Hold every attach after the first for this long before accepting it
    /// (a daemon that is slow to come back).
    attach_delay: Duration,
    /// Socket routes whose upgrade the daemon refuses, with the HTTP answer.
    /// It goes through the native transport, so the client parses it itself.
    upgrade_refusals: HashMap<&'static str, (u16, serde_json::Value)>,
    /// Upgrades refused that way, by route.
    refused_upgrades: HashMap<String, u32>,
    /// The pinned isolation profile the scripted daemon reports.
    sandbox_profile: Option<String>,
}

/// What the scripted daemon does with the next request to `(method, route)`.
struct Fault {
    method: &'static str,
    route: &'static str,
    reply: Reply,
}

enum Reply {
    /// Answer with this status and body.
    Status(u16, serde_json::Value),
    /// Never answer: the transport times the request out.
    Timeout,
    /// The connection breaks after the request was written.
    Broken,
}

/// The scripted worktree's changed files.
fn panel_git() -> Section<GitStatusView> {
    Section::Ready(GitStatusView {
        files: vec![GitFileView {
            path: "a.rs".into(),
            code: " M".into(),
            blob: "b1".into(),
        }],
        truncated: false,
        index_tree: None,
    })
}

impl State {
    fn current(&self, topic: &str) -> Option<String> {
        if self.malformed.contains(topic) {
            return Some("{\"not\": a body".into());
        }
        let t = TopicId::parse(topic);
        Some(
            match &t {
                TopicId::Sessions => serde_json::to_string(&SessionsView {
                    sessions: self
                        .sessions
                        .iter()
                        .map(|s| thegn_proto::control_dto::SessionInfo {
                            id: s.id.clone(),
                            worktree: s.worktree.clone(),
                            program: s.program.clone(),
                            cwd: s.cwd.clone(),
                            rows: s.rows,
                            cols: s.cols,
                            attached_clients: s.attached_clients,
                            exited_at_ms: s.exited_at_ms,
                            exit_code: s.exit_code,
                            ..Default::default()
                        })
                        .collect(),
                    truncated: false,
                }),
                TopicId::Worktrees => serde_json::to_string(&WorktreesView {
                    worktrees: demo::worktrees(),
                    truncated: false,
                }),
                TopicId::Status => serde_json::to_string(&StatusView {
                    daemon_version: "scripted".into(),
                    daemon_id: "d1".into(),
                    session_count: self.sessions.len() as u32,
                    accepting: true,
                    ..Default::default()
                }),
                TopicId::Sidebar => {
                    let worktree = demo::worktrees()[1].clone();
                    serde_json::to_string(&SidebarView {
                        worktrees: vec![SidebarWorktreeView {
                            id: worktree.id,
                            path: worktree.path,
                            workspace_slug: "demo".into(),
                            workspace_name: "Demo".into(),
                            repo_root: worktree.repo_root,
                            branch: worktree.branch,
                            dirty: 2,
                            ahead: 1,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                }
                TopicId::Weather => serde_json::to_string(&WeatherView {
                    reading: Some(WeatherReading {
                        place: "Oslo".into(),
                        description: "Partly cloudy".into(),
                        temp: 7.5,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                TopicId::Panel(w) => serde_json::to_string(&PanelView {
                    worktree: w.clone(),
                    git: panel_git(),
                    pr: self.pr_section(),
                    ci: Section::NotConfigured,
                    truncated: false,
                }),
                // The client follows a panel as one topic per section.
                TopicId::PanelSection { section, .. } => match section {
                    PanelSection::Git => serde_json::to_string(&panel_git()),
                    PanelSection::Pr => serde_json::to_string(&self.pr_section()),
                    PanelSection::Ci => serde_json::to_string(&Section::<CiView>::NotConfigured),
                    // The scripted daemon has no review section.
                    PanelSection::Review => return None,
                },
                _ => return None,
            }
            .expect("view body serializes"),
        )
    }

    fn pr_section(&self) -> Section<PrView> {
        if self.pr_unavailable {
            Section::Unavailable {
                detail: "provider temporarily unavailable".into(),
            }
        } else {
            Section::NotConfigured
        }
    }

    fn send_view(&self, frame: EventFrame) {
        if let Some(tx) = &self.view_tx {
            // best-effort: the view connection may be closing.
            let _ = tx.unbounded_send(WsIncoming::Binary(frame.encode()));
        }
    }

    /// Send `topic`'s snapshot at its current revision (a subscribe, or a
    /// resubscribe after a gap).
    fn snapshot(&mut self, topic: &str) {
        let Some(body) = self.current(topic) else {
            return;
        };
        let rev = *self.view_revs.entry(topic.to_string()).or_insert(1);
        self.send_view(EventFrame::ViewSnapshot {
            topic: topic.into(),
            epoch: 1,
            incarnation: 1,
            rev,
            schema: 1,
            stale: false,
            stale_since_ms: None,
            body: body.into(),
        });
    }

    /// The topic changed: bump it and send the delta to a subscriber.
    fn changed(&mut self, topic: &str) {
        let Some(body) = self.current(topic) else {
            return;
        };
        let rev = self.view_revs.entry(topic.to_string()).or_insert(1);
        let base_rev = *rev;
        *rev += 1;
        let rev = *rev;
        if self.view_topics.contains(topic) {
            self.send_view(EventFrame::ViewDelta {
                topic: topic.into(),
                epoch: 1,
                incarnation: 1,
                base_rev,
                rev,
                body: body.into(),
            });
        }
    }
}

#[derive(Clone)]
struct Daemon(Arc<Mutex<State>>);

fn json(status: u16, v: serde_json::Value) -> HttpResponse {
    HttpResponse {
        status,
        body: v.to_string().into_bytes(),
    }
}

/// The path without its query (the client adds `caps=` to every socket).
fn route(path: &str) -> &str {
    path.split('?').next().unwrap_or(path)
}

fn query(path: &str, key: &str) -> Option<String> {
    path.split_once('?')?
        .1
        .split('&')
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")).map(str::to_owned))
}

impl Daemon {
    fn route(&self, req: HttpRequest) -> HttpResponse {
        let mut st = self.0.lock().unwrap();
        match (req.method, req.path.split('?').next().unwrap_or("")) {
            ("GET", "/v1/worktrees") => {
                json(200, serde_json::json!({ "worktrees": demo::worktrees() }))
            }
            ("GET", "/v1/sessions") => json(200, serde_json::json!({ "sessions": st.sessions })),
            ("POST", "/v1/sessions") => {
                let spec: thegn_proto::control_dto::OpenSpec =
                    serde_json::from_slice(req.body.as_deref().unwrap_or(b"{}")).unwrap();
                st.raw_opens.push(spec.clone());
                st.opened += 1;
                st.open_argvs.push(spec.argv.clone());
                let info = SessionInfo {
                    id: format!("live-{}", st.opened),
                    worktree: spec.worktree.clone(),
                    program: "sh".into(),
                    cwd: spec.cwd,
                    rows: spec.rows,
                    cols: spec.cols,
                    attached_clients: 1,
                    ..Default::default()
                };
                st.sessions.push(info.clone());
                st.changed("sessions");
                st.changed("status");
                json(200, serde_json::to_value(info).unwrap())
            }
            ("POST", "/v1/launch/open") => {
                let request: thegn_proto::control_dto::LaunchOpenReq =
                    serde_json::from_slice(req.body.as_deref().unwrap_or(b"{}")).unwrap();
                st.launch_requests.push(request.clone());
                let program = match request.id.strip_prefix("tool:") {
                    None if request.id == "shell" => "sh".to_owned(),
                    Some(name) if st.catalog_tools.contains(name) => name.to_owned(),
                    _ => {
                        return json(
                            404,
                            serde_json::json!({ "error": "unknown launch catalog id", "code": "not_found" }),
                        );
                    }
                };
                let id = if st.unlisted_launches {
                    format!("reply-only-{program}")
                } else {
                    st.opened += 1;
                    let id = format!("live-{}", st.opened);
                    st.sessions.push(SessionInfo {
                        id: id.clone(),
                        worktree: Some(request.worktree.clone()),
                        program: program.clone(),
                        cwd: Some(request.worktree.clone()),
                        rows: request.rows,
                        cols: request.cols,
                        attached_clients: 1,
                        ..Default::default()
                    });
                    st.changed("sessions");
                    st.changed("status");
                    id
                };
                let reply = thegn_proto::control_dto::LaunchOpenReply {
                    sessions: vec![thegn_proto::control_dto::SessionInfo {
                        id,
                        worktree: Some(request.worktree),
                        program,
                        rows: request.rows,
                        cols: request.cols,
                        ..Default::default()
                    }],
                    split: false,
                };
                json(200, serde_json::to_value(reply).unwrap())
            }
            // The poll path's panel reads: the same facts the view body holds.
            ("GET", "/v1/git/status") => json(
                200,
                serde_json::json!({ "files": [{ "code": " M", "path": "a.rs", "blob": "b1" }] }),
            ),
            ("GET", "/v1/git/diff") => {
                let path = query(&req.path, "path");
                if let Some(path) = path {
                    json(
                        200,
                        serde_json::json!({"worktree":"/demo","diff_id":"scripted-diff","base":"main","target":"abc","total_files":1,"files":[],"file":{"path":path,"total_hunks":1,"hunks":[{"header":"@@ -1 +1 @@","lines":[{"kind":"del","text":"old","old_lineno":1},{"kind":"add","text":"new","new_lineno":1}],"truncated":false}]}}),
                    )
                } else {
                    json(
                        200,
                        serde_json::json!({"worktree":"/demo","diff_id":"scripted-diff","base":"main","target":"abc","total_files":1,"files":[{"path":"a.rs","additions":1,"deletions":1,"hunks":1}],"next_offset":null}),
                    )
                }
            }
            ("POST", "/v1/git/stage") => {
                st.git_calls.push("stage".into());
                json(200, serde_json::json!({"staged":1}))
            }
            ("POST", "/v1/git/commit") => {
                st.git_calls.push("commit".into());
                json(200, serde_json::json!({"commit":"deadbeef"}))
            }
            ("POST", "/v1/git/sync") => {
                let op = req
                    .body
                    .as_deref()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
                    .and_then(|v| {
                        v.get("op")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                st.git_calls.push(op.clone());
                json(200, serde_json::json!({"op":op,"note":"ok"}))
            }
            ("GET", "/v1/pr/status") => json(200, serde_json::json!({ "prs": [] })),
            ("GET", "/v1/worktrees/sandbox-profile") => json(
                200,
                serde_json::json!({
                    "worktree": query(&req.path, "worktree").unwrap_or_default(),
                    "profile": st.sandbox_profile,
                }),
            ),
            ("DELETE", p) if p.starts_with("/v1/sessions/") => {
                let id = p.trim_start_matches("/v1/sessions/").to_owned();
                let before = st.sessions.len();
                st.sessions.retain(|s| s.id != id);
                if st.sessions.len() == before {
                    json(
                        404,
                        serde_json::json!({ "error": "no such session", "code": "not_found" }),
                    )
                } else {
                    st.changed("sessions");
                    json(200, serde_json::json!({}))
                }
            }
            ("GET", "/v1/ci/runs") => json(
                412,
                serde_json::json!({ "error": "no forge", "code": "failed_precondition" }),
            ),
            _ => json(
                404,
                serde_json::json!({ "error": "not found", "code": "not_found" }),
            ),
        }
    }

    fn ws(&self, path: &str) -> Box<dyn WsConnection> {
        let (tx, rx) = mpsc::unbounded();
        let (views, sidebar, launch, idempotency) = {
            let mut state = self.0.lock().unwrap();
            if route(path) == "/v1/events" {
                state.feed_tx = Some(tx.clone());
            }
            (state.views, state.sidebar, state.launch, state.idempotency)
        };
        let mut features = vec![thegn_proto::features::FEATURE_OBSERVER_READONLY.to_string()];
        if views {
            features.push(thegn_proto::features::FEATURE_VIEWS_V1.into());
        }
        if sidebar {
            features.push(thegn_proto::features::FEATURE_SIDEBAR_V1.into());
        }
        if launch {
            features.push(thegn_proto::features::FEATURE_LAUNCH_V1.into());
        }
        if idempotency {
            features.push(thegn_proto::features::FEATURE_IDEMPOTENCY_V1.into());
        }
        let hello = EventFrame::Hello(Hello {
            proto: PROTO_VERSION,
            proto_min: 0,
            proto_max: 0,
            server: "scripted daemon".into(),
            scopes: vec![],
            features,
            limits: Box::default(),
        });
        // best-effort: the receiver is held by the connection built below.
        let _ = tx.unbounded_send(WsIncoming::Binary(hello.encode()));
        let mut conn = MockWs {
            rx,
            tx,
            daemon: self.clone(),
            session: None,
            observer: false,
            seq: 1,
            views: route(path) == "/v1/views",
        };
        if conn.views {
            let mut st = self.0.lock().unwrap();
            st.view_tx = Some(conn.tx.clone());
            st.view_topics.clear();
        }
        if let Some(rest) = path.strip_prefix("/v1/sessions/")
            && let Some((session, _)) = rest.split_once("/attach")
        {
            let rows: u16 = query(path, "rows")
                .and_then(|v| v.parse().ok())
                .unwrap_or(24);
            let cols: u16 = query(path, "cols")
                .and_then(|v| v.parse().ok())
                .unwrap_or(80);
            conn.observer = query(path, "observer").as_deref() == Some("true");
            conn.session = Some(session.to_string());
            self.0
                .lock()
                .unwrap()
                .attaches
                .push((session.to_string(), rows, cols, conn.observer));
            let snap = EventFrame::PaneSnapshot {
                session: session.into(),
                seq: 1,
                cols,
                rows,
                bytes: b"$ ".to_vec(),
            };
            // best-effort: as above.
            let _ = conn.tx.unbounded_send(WsIncoming::Binary(snap.encode()));
            self.0.lock().unwrap().attach_txs.push(conn.tx.clone());
        }
        Box::new(conn)
    }
}

struct MockWs {
    rx: mpsc::UnboundedReceiver<WsIncoming>,
    tx: mpsc::UnboundedSender<WsIncoming>,
    daemon: Daemon,
    session: Option<String>,
    observer: bool,
    seq: u64,
    /// This is the view socket.
    views: bool,
}

impl WsConnection for MockWs {
    fn recv(&mut self) -> BoxFuture<'_, WsIncoming> {
        Box::pin(async move {
            self.rx.next().await.unwrap_or(WsIncoming::Closed {
                clean: false,
                reason: "gone".into(),
            })
        })
    }

    fn send(&mut self, msg: WsOutgoing) -> BoxFuture<'_, Result<(), ClientError>> {
        match msg {
            WsOutgoing::Binary(bytes) => {
                let mut st = self.daemon.0.lock().unwrap();
                if self.observer {
                    st.observer_inputs.extend_from_slice(&bytes);
                } else {
                    st.inputs.extend_from_slice(&bytes);
                    drop(st);
                    self.seq += 1;
                    if let Some(session) = &self.session {
                        let echo = EventFrame::PaneDelta {
                            session: session.clone(),
                            seq: self.seq,
                            bytes,
                        };
                        // best-effort: the connection may be closing.
                        let _ = self.tx.unbounded_send(WsIncoming::Binary(echo.encode()));
                    }
                }
            }
            WsOutgoing::Text(t) if self.views => {
                let mut st = self.daemon.0.lock().unwrap();
                match serde_json::from_str::<ViewCommand>(&t) {
                    Ok(ViewCommand::Subscribe { topics }) => {
                        for topic in topics {
                            let name = topic.wire();
                            *st.subscribes.entry(name.clone()).or_default() += 1;
                            st.view_topics.insert(name.clone());
                            st.snapshot(&name);
                        }
                    }
                    Ok(ViewCommand::Unsubscribe { topics }) => {
                        for topic in topics {
                            st.view_topics.remove(&topic.wire());
                        }
                    }
                    // This fake daemon's topics follow events, not time: a refresh
                    // has nothing to rebuild.
                    Ok(ViewCommand::Refresh { .. }) => {}
                    Err(e) => {
                        panic!("the client sent a view command the daemon cannot read: {e}: {t}")
                    }
                }
            }
            WsOutgoing::Text(t) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t)
                    && v["type"] == "resize"
                {
                    let (r, c) = (
                        v["rows"].as_u64().unwrap_or(0) as u16,
                        v["cols"].as_u64().unwrap_or(0) as u16,
                    );
                    self.daemon.0.lock().unwrap().resizes.push((r, c));
                }
            }
            WsOutgoing::Close => {
                // best-effort: the connection may already be gone.
                let _ = self.tx.unbounded_send(WsIncoming::Closed {
                    clean: true,
                    reason: "bye".into(),
                });
            }
        }
        Box::pin(async { Ok(()) })
    }
}

/// Open `path` with the native transport against a peer that answers the
/// upgrade with `status` and `body`: the error is the one the client library
/// builds from the wire, never one written by hand here.
async fn refused_upgrade(
    path: String,
    status: u16,
    body: serde_json::Value,
) -> Result<Box<dyn WsConnection>, ClientError> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let body = body.to_string();
    let answer = format!(
        "HTTP/1.1 {status} Refused\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let endpoint = thegn_client::Endpoint::Tcp {
        addr: "127.0.0.1:9".into(),
        token: "tgc1_abc".into(),
    };
    let transport =
        thegn_client::platform::NativeTransport::new(endpoint).with_in_process_dialer(move || {
            let answer = answer.clone();
            Box::pin(async move {
                let (client, mut daemon) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        assert_ne!(daemon.read_buf(&mut request).await.unwrap(), 0);
                    }
                    daemon.write_all(answer.as_bytes()).await.unwrap();
                });
                Ok(client)
            })
        });
    transport.websocket(path).await
}

struct Scripted(Daemon);

impl Transport for Scripted {
    fn request(&self, req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, ClientError>> {
        let method = req.method;
        let path = route(&req.path).to_owned();
        let asked = req.timeout;
        let fault = {
            let mut st = self.0.0.lock().unwrap();
            st.requests.push((method.to_owned(), path.clone(), asked));
            st.faults
                .iter()
                .position(|f| f.method == method && f.route == path)
                .map(|i| st.faults.remove(i).reply)
        };
        match fault {
            Some(Reply::Timeout) => Box::pin(async move {
                Err(ClientError::RequestTimeout {
                    timeout: asked.unwrap_or_default(),
                })
            }),
            Some(Reply::Broken) => {
                Box::pin(async { Err(ClientError::Transport("connection reset".into())) })
            }
            Some(Reply::Status(status, body)) => Box::pin(async move { Ok(json(status, body)) }),
            None => {
                let r = self.0.route(req);
                Box::pin(async move { Ok(r) })
            }
        }
    }
    fn websocket(&self, path: String) -> BoxFuture<'_, Result<Box<dyn WsConnection>, ClientError>> {
        if route(&path) == "/v1/views" {
            let mut st = self.0.0.lock().unwrap();
            st.view_attempts += 1;
            if let Some((status, left)) = st.views_busy
                && left > 0
            {
                st.views_busy = Some((status, left - 1));
                // Status 0 stands for the upgraded socket's text-frame
                // refusal, which the library reports as `Refused`.
                if status == 0 {
                    return Box::pin(async {
                        Err(ClientError::Refused("at the stream limit".into()))
                    });
                }
                let body =
                    serde_json::json!({ "error": "too many streams", "code": "rate_limited" });
                return Box::pin(refused_upgrade(path, status, body));
            }
            if st.views_refused {
                let body = serde_json::Value::String("no such route".into());
                return Box::pin(refused_upgrade(path, 404, body));
            }
        }
        {
            let mut st = self.0.0.lock().unwrap();
            if let Some((status, body)) = st.upgrade_refusals.get(route(&path)).cloned() {
                *st.refused_upgrades
                    .entry(route(&path).to_owned())
                    .or_default() += 1;
                return Box::pin(refused_upgrade(path, status, body));
            }
        }
        // A daemon slow to take a reconnect back: the first attach is prompt.
        let delay = {
            let st = self.0.0.lock().unwrap();
            if path.contains("/attach") && !st.attaches.is_empty() {
                st.attach_delay
            } else if route(&path) == "/v1/events" {
                st.feed_delay
            } else {
                Duration::ZERO
            }
        };
        let c = self.0.ws(&path);
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(c)
        })
    }
    fn sleep(&self, delay: Duration) -> BoxFuture<'_, ()> {
        Box::pin(tokio::time::sleep(delay))
    }
}

// ---- the harness ----------------------------------------------------------

struct Quiet;
impl Waker for Quiet {
    fn wake(&self) {}
}

struct Harness {
    cmds: mpsc::UnboundedSender<NetCmd>,
    rx: std::sync::mpsc::Receiver<NetEvent>,
    trace: RefCell<Vec<NetEvent>>,
}

impl Harness {
    fn send(&self, c: NetCmd) {
        self.cmds.unbounded_send(c).unwrap();
    }

    fn drain(&self) {
        self.trace.borrow_mut().extend(self.rx.try_iter());
    }

    async fn until(&self, what: &str, f: impl Fn(&[NetEvent]) -> bool) {
        for _ in 0..2500 {
            self.drain();
            if f(&self.trace.borrow()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!(
            "timed out waiting for {what}; trace: {:#?}",
            self.trace.borrow()
        );
    }

    async fn settle(&self) {
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        self.drain();
    }
}

/// Whether `pwd\r` reached the program: the scripted daemon echoes what it is
/// sent; the demo shell answers `pwd` with the working directory.
fn pwd_arrived(screen: &str) -> bool {
    screen.contains("pwd") || screen.contains("merry-stream")
}

fn screen(term: &PaneTerm) -> String {
    let emu = term.lock();
    let (rows, _) = emu.size();
    (0..rows)
        .filter_map(|r| emu.row_text(r))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every cell's text, styled or not (`screen` skips rows with any styled cell,
/// which is every row of a program that draws in colour or bold).
fn plain(term: &PaneTerm) -> String {
    let emu = term.lock();
    let (rows, cols) = emu.size();
    (0..rows)
        .map(|r| {
            (0..cols)
                .map(|c| {
                    emu.cell(r, c)
                        .map(|g| {
                            if g.text.is_empty() {
                                " ".to_string()
                            } else {
                                g.text
                            }
                        })
                        .unwrap_or_default()
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_view(e: &NetEvent, topic: &Topic) -> bool {
    matches!(e, NetEvent::View { topic: t, .. } if t == topic)
}

/// The milestones both drivers must reach, in first-occurrence order.
fn milestones(trace: &[NetEvent]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    let mut add = |m: &'static str| {
        if !out.contains(&m) {
            out.push(m);
        }
    };
    for e in trace {
        match e {
            NetEvent::View {
                topic: Topic::Worktrees,
                ..
            } => add("worktrees"),
            NetEvent::View {
                topic: Topic::Sessions,
                ..
            } => add("sessions"),
            NetEvent::PaneSession { pane: 1, .. } => add("pane-session"),
            NetEvent::PaneStatus {
                pane: 1,
                status: PaneStatus::Attached { .. },
            } => add("attached"),
            _ => {}
        }
    }
    out
}

/// The scenario. Returns the milestones reached.
async fn scenario(h: &Harness) -> Vec<&'static str> {
    h.until("the roster", |t| {
        t.iter().any(|e| is_view(e, &Topic::Worktrees))
            && t.iter().any(|e| is_view(e, &Topic::Sessions))
    })
    .await;

    // Open a shell, and type and resize BEFORE the attach can have finished.
    let term = PaneTerm::new(24, 80);
    let wt = demo::worktrees()[1].path.clone();
    h.send(NetCmd::Open {
        pane: 1,
        term: term.clone(),
        worktree: Some(wt),
        rows: 24,
        cols: 80,
        kind: OpenKind::Shell,
    });
    h.send(NetCmd::Input {
        pane: 1,
        bytes: b"p".to_vec(),
    });
    h.send(NetCmd::Input {
        pane: 1,
        bytes: b"wd\r".to_vec(),
    });
    term.resize(30, 100);
    h.send(NetCmd::Resize {
        pane: 1,
        rows: 30,
        cols: 100,
    });
    h.until("the pane's session and attach", |t| {
        t.iter()
            .any(|e| matches!(e, NetEvent::PaneSession { pane: 1, .. }))
            && t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::PaneStatus {
                        pane: 1,
                        status: PaneStatus::Attached { .. }
                    }
                )
            })
    })
    .await;
    for _ in 0..2500 {
        if pwd_arrived(&screen(&term)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let text = screen(&term);
    assert!(
        pwd_arrived(&text),
        "the input typed during the attach must arrive, screen:\n{text}"
    );
    assert_eq!(term.size(), (30, 100));

    // An observer of a session that already exists must never be typed into.
    let observed = demo::sessions()[0].id.clone();
    let oterm = PaneTerm::new(30, 100);
    h.send(NetCmd::Attach {
        pane: 2,
        term: oterm.clone(),
        session: observed,
        interactive: false,
        rows: 30,
        cols: 100,
    });
    h.send(NetCmd::Input {
        pane: 2,
        bytes: b"SECRET".to_vec(),
    });
    h.settle().await;
    assert!(
        !screen(&oterm).contains("SECRET"),
        "an observer received input"
    );

    // A refresh produces a fresh roster.
    let before = h
        .trace
        .borrow()
        .iter()
        .filter(|e| is_view(e, &Topic::Sessions))
        .count();
    h.send(NetCmd::Refresh);
    h.until("a refreshed roster", |t| {
        t.iter().filter(|e| is_view(e, &Topic::Sessions)).count() > before
    })
    .await;

    // A detached pane stops being fed.
    h.send(NetCmd::Detach { pane: 1 });
    h.settle().await;
    let frozen = screen(&term);
    h.send(NetCmd::Input {
        pane: 1,
        bytes: b"after".to_vec(),
    });
    h.settle().await;
    assert_eq!(screen(&term), frozen, "a detached pane must not change");
    h.drain();
    milestones(&h.trace.borrow())
}

fn run_local<F: std::future::Future<Output = ()>>(f: F) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, f);
}

fn harness() -> (Harness, mpsc::UnboundedReceiver<NetCmd>, NetSink) {
    let (cmds, crx) = mpsc::unbounded();
    let (sink, rx) = NetSink::new(Arc::new(Quiet));
    (
        Harness {
            cmds,
            rx,
            trace: RefCell::new(Vec::new()),
        },
        crx,
        sink,
    )
}

fn demo_milestones() -> Vec<&'static str> {
    let mut out = Vec::new();
    run_local(async {
        let (h, crx, sink) = harness();
        let driver = tokio::task::spawn_local(demo::run(crx, sink));
        out = scenario(&h).await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    out
}

/// How the scripted daemon presents itself.
#[derive(Clone, Copy)]
enum Daemons {
    /// Has the view stream.
    Stream,
    /// Has the view stream and the typed sidebar topic.
    StreamWithSidebar,
    /// Predates it: no `views.v1`.
    Old,
    /// Advertises it but refuses the socket.
    Refusing,
}

fn scripted(kind: Daemons) -> Daemon {
    scripted_with_pr_unavailable(kind, false)
}

fn scripted_with_pr_unavailable(kind: Daemons, pr_unavailable: bool) -> Daemon {
    Daemon(Arc::new(Mutex::new(State {
        sessions: demo::sessions(),
        views: !matches!(kind, Daemons::Old),
        sidebar: matches!(kind, Daemons::StreamWithSidebar),
        views_refused: matches!(kind, Daemons::Refusing),
        pr_unavailable,
        ..State::default()
    })))
}

/// Give the daemon a `[[tools]]` entry for each name.
fn configure_tools(d: &Daemon, names: &[&str]) {
    let mut st = d.0.lock().unwrap();
    st.catalog_tools
        .extend(names.iter().map(|n| (*n).to_owned()));
}

fn live_milestones(kind: Daemons) -> (Vec<&'static str>, Daemon, Vec<NetEvent>) {
    let daemon = scripted(kind);
    let mut out = Vec::new();
    let mut trace = Vec::new();
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        out = scenario(&h).await;
        // The live driver also tells the app what the daemon is.
        {
            let t = h.trace.borrow();
            assert!(
                t.iter()
                    .any(|e| matches!(e, NetEvent::Conn(crate::net::ConnState::Connected))),
                "{t:#?}"
            );
            assert!(
                t.iter()
                    .any(|e| matches!(e, NetEvent::Features(f) if f.observer_readonly))
            );
        }
        trace = h.trace.borrow().clone();
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    (out, daemon, trace)
}

fn assert_live_scenario(m: &[&'static str], daemon: &Daemon) {
    assert_eq!(m, ["worktrees", "sessions", "pane-session", "attached"]);
    let st = daemon.0.lock().unwrap();
    assert_eq!(
        st.inputs, b"pwd\r",
        "everything typed before the attach reached the PTY, in order"
    );
    assert!(st.observer_inputs.is_empty());
    assert_eq!(
        st.resizes.last(),
        Some(&(30, 100)),
        "the resize sent before the attach was replayed: {:?}",
        st.resizes
    );
    let opened = st
        .attaches
        .iter()
        .find(|a| a.0.starts_with("live-"))
        .expect("the opened session was attached");
    assert!(!opened.3, "the opened shell attaches interactively");
}

mod programs;
mod robust;
mod worktree_opens;

#[test]
fn the_demo_driver_passes_the_scenario() {
    assert_eq!(
        demo_milestones(),
        ["worktrees", "sessions", "pane-session", "attached"]
    );
}

#[test]
fn demo_launch_creates_a_fresh_catalog_program_session_and_attaches_that_id() {
    run_local(async {
        let (h, crx, sink) = harness();
        let driver = tokio::task::spawn_local(demo::run(crx, sink));
        h.until("demo sessions", |trace| {
            trace.iter().any(|e| is_view(e, &Topic::Sessions))
        })
        .await;
        let existing_term = PaneTerm::new(30, 100);
        h.send(NetCmd::Attach {
            pane: 76,
            term: existing_term.clone(),
            session: "top-a1b2".into(),
            interactive: false,
            rows: 30,
            cols: 100,
        });
        for _ in 0..2500 {
            h.drain();
            if plain(&existing_term).contains("PID USER") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            plain(&existing_term).contains("PID USER"),
            "the existing session shows its own program, size {:?}, status {:?}, screen:\n{}",
            existing_term.size(),
            h.trace
                .borrow()
                .iter()
                .filter(|e| matches!(e, NetEvent::PaneStatus { pane: 76, .. }))
                .collect::<Vec<_>>(),
            plain(&existing_term)
        );
        h.send(NetCmd::LaunchOpen {
            body: thegn_proto::control_dto::LaunchOpenReq {
                id: "tool:lazygit".into(),
                worktree: demo::worktrees()[1].path.clone(),
                rows: 41,
                cols: 79,
                env: Vec::new(),
            },
            generation: 1,
        });
        h.until("demo launch reply", |trace| {
            trace
                .iter()
                .any(|e| matches!(e, NetEvent::LaunchOpenResult { generation: 1, .. }))
        })
        .await;
        let reply = h
            .trace
            .borrow()
            .iter()
            .find_map(|e| match e {
                NetEvent::LaunchOpenResult {
                    generation: 1,
                    result: Ok(reply),
                } => Some(reply.clone()),
                _ => None,
            })
            .expect("launch reply");
        assert_eq!(reply.sessions.len(), 1);
        let launched = &reply.sessions[0];
        assert_eq!(launched.program, "lazygit");
        assert_ne!(launched.id, "top-a1b2");
        assert_eq!((launched.rows, launched.cols), (41, 79));
        let term = PaneTerm::new(41, 79);
        h.send(NetCmd::Attach {
            pane: 77,
            term: term.clone(),
            session: launched.id.clone(),
            interactive: true,
            rows: 41,
            cols: 79,
        });
        h.until("launched screen", |_| plain(&term).contains("lazygit"))
            .await;
        let text = plain(&term);
        assert!(text.contains("lazygit"));
        assert!(!text.contains("btop"));
        h.send(NetCmd::Input {
            pane: 76,
            bytes: b"must-not-type".to_vec(),
        });
        h.settle().await;
        assert!(
            !plain(&existing_term).contains("must-not-type")
                && plain(&existing_term).contains("PID USER"),
            "launch leaves the existing observer's session and mode unchanged (it is still its own program, and typing at it goes nowhere)"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn demo_tui_exit_and_idle_detach_finish_the_session_pump() {
    run_local(async {
        let (h, crx, sink) = harness();
        let driver = tokio::task::spawn_local(demo::run(crx, sink));

        let tui_term = PaneTerm::new(24, 80);
        h.send(NetCmd::Open {
            pane: 78,
            term: tui_term.clone(),
            worktree: None,
            rows: 24,
            cols: 80,
            kind: OpenKind::Tui,
        });
        h.until("opened demo TUI", |trace| {
            trace
                .iter()
                .any(|event| matches!(event, NetEvent::PaneSession { pane: 78, .. }))
        })
        .await;
        let session = h
            .trace
            .borrow()
            .iter()
            .find_map(|event| match event {
                NetEvent::PaneSession { pane: 78, session } => Some(session.clone()),
                _ => None,
            })
            .expect("TUI session id");
        assert!(plain(&tui_term).contains("browser TUI fixture"));

        h.send(NetCmd::Input {
            pane: 78,
            bytes: b"q".to_vec(),
        });
        h.until("TUI exit and roster", |trace| {
            trace.iter().any(|event| {
                matches!(
                    event,
                    NetEvent::PaneStatus {
                        pane: 78,
                        status: PaneStatus::Exited(Some(0))
                    }
                )
            }) && trace.iter().any(|event| {
                matches!(event,
                    NetEvent::View { topic: Topic::Sessions, body: ViewBody::Sessions(rows), .. }
                    if rows.iter().any(|row| row.id == session && row.exited_at_ms.is_some()
                        && row.exit_code == Some(0) && row.attached_clients == 0))
            })
        })
        .await;

        let retry_term = PaneTerm::new(24, 80);
        h.send(NetCmd::Open {
            pane: 79,
            term: retry_term.clone(),
            worktree: None,
            rows: 24,
            cols: 80,
            kind: OpenKind::Shell,
        });
        h.until("opened replacement target", |trace| {
            trace.iter().any(|event| {
                matches!(
                    event,
                    NetEvent::PaneStatus {
                        pane: 79,
                        status: PaneStatus::Attached { .. }
                    }
                )
            })
        })
        .await;
        retry_term.take_dirty();
        let before_replace = plain(&retry_term);
        h.send(NetCmd::Attach {
            pane: 79,
            term: retry_term.clone(),
            session: session.clone(),
            interactive: true,
            rows: 24,
            cols: 80,
        });
        h.until("exited session reattach", |trace| {
            trace.iter().any(|event| {
                matches!(
                    event,
                    NetEvent::PaneStatus {
                        pane: 79,
                        status: PaneStatus::Exited(Some(0))
                    }
                )
            })
        })
        .await;
        let after_attach = plain(&retry_term);
        assert_ne!(
            after_attach, before_replace,
            "replacement publishes the exited session's terminal"
        );
        assert_eq!(retry_term.size(), (24, 80));
        retry_term.take_dirty();
        h.send(NetCmd::Input {
            pane: 79,
            bytes: b"after".to_vec(),
        });
        h.send(NetCmd::Resize {
            pane: 79,
            rows: 31,
            cols: 101,
        });
        h.settle().await;
        assert_eq!(
            plain(&retry_term),
            after_attach,
            "an exited fixture cannot restart when reattached"
        );
        assert_eq!(
            retry_term.size(),
            (24, 80),
            "the retired pane slot cannot resize the replacement terminal"
        );
        assert!(
            !retry_term.take_dirty(),
            "the retired pane slot cannot publish input or resize output"
        );

        let shell_term = PaneTerm::new(24, 80);
        h.send(NetCmd::Open {
            pane: 80,
            term: shell_term.clone(),
            worktree: None,
            rows: 24,
            cols: 80,
            kind: OpenKind::Shell,
        });
        h.until("opened idle shell", |trace| {
            trace.iter().any(|event| {
                matches!(
                    event,
                    NetEvent::PaneStatus {
                        pane: 80,
                        status: PaneStatus::Attached { .. }
                    }
                )
            })
        })
        .await;
        shell_term.take_dirty();
        h.send(NetCmd::Resize {
            pane: 80,
            rows: 31,
            cols: 101,
        });
        h.settle().await;
        assert_eq!(
            shell_term.size(),
            (31, 101),
            "empty script resize still updates and publishes terminal geometry"
        );
        assert!(
            shell_term.take_dirty(),
            "empty script resize still publishes pane output"
        );
        h.send(NetCmd::Detach { pane: 80 });
        h.settle().await;
        let frozen = plain(&shell_term);
        h.send(NetCmd::Input {
            pane: 80,
            bytes: b"must not revive".to_vec(),
        });
        h.settle().await;
        assert_eq!(
            plain(&shell_term),
            frozen,
            "detaching an idle pump prevents later input from reviving it"
        );

        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn the_live_driver_on_the_view_stream_passes_the_scenario() {
    let (m, daemon, _) = live_milestones(Daemons::Stream);
    assert_live_scenario(&m, &daemon);
    let st = daemon.0.lock().unwrap();
    assert_eq!(st.view_attempts, 1, "one view socket for the whole run");
    for t in ["sessions", "worktrees", "status"] {
        assert!(
            st.view_topics.contains(t),
            "{t} is followed: {:?}",
            st.view_topics
        );
    }
}

#[test]
fn a_daemon_without_views_is_polled_and_its_view_socket_is_never_opened() {
    let (m, daemon, _) = live_milestones(Daemons::Old);
    assert_live_scenario(&m, &daemon);
    assert_eq!(
        daemon.0.lock().unwrap().view_attempts,
        0,
        "an older daemon has no such socket to ask for"
    );
}

#[test]
fn an_advertised_but_refused_view_socket_falls_back_to_polling() {
    let (m, daemon, trace) = live_milestones(Daemons::Refusing);
    assert_live_scenario(&m, &daemon);
    assert_eq!(
        daemon.0.lock().unwrap().view_attempts,
        1,
        "tried once, then gave up on it"
    );
    assert!(
        trace.iter().any(|e| is_view(e, &Topic::Sessions)),
        "the chrome still arrived"
    );
}

#[test]
fn launch_reply_keeps_its_id_even_before_the_sessions_topic_lists_it() {
    let daemon = scripted(Daemons::Stream);
    configure_tools(&daemon, &["lazygit"]);
    daemon.0.lock().unwrap().unlisted_launches = true;
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        h.until("initial sessions", |trace| {
            trace.iter().any(|e| is_view(e, &Topic::Sessions))
        })
        .await;
        h.send(NetCmd::LaunchOpen {
            body: thegn_proto::control_dto::LaunchOpenReq {
                id: "tool:lazygit".into(),
                worktree: demo::worktrees()[1].path.clone(),
                rows: 41,
                cols: 79,
                env: Vec::new(),
            },
            generation: 1,
        });
        h.until("launch reply", |trace| {
            trace
                .iter()
                .any(|e| matches!(e, NetEvent::LaunchOpenResult { generation: 1, .. }))
        })
        .await;
        {
            let state = daemon.0.lock().unwrap();
            assert_eq!(state.launch_requests.len(), 1);
            assert_eq!(state.launch_requests[0].id, "tool:lazygit");
            assert!(
                !state.sessions.iter().any(|s| s.id == "reply-only-lazygit"),
                "the reply id is deliberately absent from the sessions topic"
            );
        }
        let reply = h
            .trace
            .borrow()
            .iter()
            .find_map(|e| match e {
                NetEvent::LaunchOpenResult {
                    generation: 1,
                    result: Ok(reply),
                } => Some(reply.clone()),
                _ => None,
            })
            .expect("launch response");
        assert_eq!(reply.sessions[0].id, "reply-only-lazygit");
        assert_eq!(reply.sessions[0].program, "lazygit");
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

#[test]
fn both_drivers_reach_the_same_milestones_in_the_same_order() {
    let demo = demo_milestones();
    assert_eq!(demo, live_milestones(Daemons::Stream).0);
    assert_eq!(demo, live_milestones(Daemons::Old).0);
}

#[test]
fn live_git_diff_and_mutation_requests_match_the_daemon_routes() {
    run_local(async {
        let daemon = scripted(Daemons::Old);
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(daemon.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        h.until("connection", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::Conn(crate::net::ConnState::Connected)))
        })
        .await;
        h.send(NetCmd::GitDiffList {
            worktree: "/demo".into(),
            offset: 0,
            req: 11,
        });
        h.until("diff listing", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::GitDiffList { req: 11, result: Ok(reply) } if reply.files.len() == 1))
        })
        .await;
        h.send(NetCmd::GitDiffFile {
            worktree: "/demo".into(),
            path: "a.rs".into(),
            offset: 0,
            req: 12,
        });
        h.until("lazy file hunks", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::GitDiffFile { req: 12, result: Ok(file) } if file.hunks.len() == 1))
        })
        .await;
        h.send(NetCmd::GitStage {
            worktree: "/demo".into(),
            paths: vec!["a.rs".into()],
            staged: true,
            req: 13,
        });
        h.until("stage result", |t| t.iter().any(|e| matches!(e, NetEvent::GitResult { req: 13, operation, result: Ok(_) } if operation == "stage"))).await;
        h.send(NetCmd::GitCommit {
            worktree: "/demo".into(),
            message: "subject\nbody".into(),
            expected_index_tree: Some("tree".into()),
            req: 14,
        });
        h.until("commit result", |t| t.iter().any(|e| matches!(e, NetEvent::GitResult { req: 14, operation, result: Ok(_) } if operation == "commit"))).await;
        h.send(NetCmd::GitSync {
            worktree: "/demo".into(),
            op: thegn_proto::control_dto::GitSyncOp::Fetch,
            req: 15,
        });
        h.until("sync result", |t| t.iter().any(|e| matches!(e, NetEvent::GitResult { req: 15, operation, result: Ok(_) } if operation == "fetch"))).await;
        assert_eq!(
            daemon.0.lock().unwrap().git_calls,
            ["stage", "commit", "fetch"]
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

/// An app that has been told everything in `trace`, in order.
fn app_from(trace: &[NetEvent]) -> crate::app::App {
    use crate::app::{App, UiEvent};
    let mut a = App::new(crate::theme::Theme::default(), false);
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    for e in trace {
        if matches!(
            e,
            NetEvent::View { .. } | NetEvent::ViewGone { .. } | NetEvent::Features(_)
        ) {
            a.update(UiEvent::Net(e.clone()));
        }
    }
    a
}

/// Roster, worktrees and one panel, then stop: what the sidebar and panel are
/// built from.
async fn chrome_only(h: &Harness, weather: bool) {
    h.until("the roster and worktrees", |t| {
        t.iter().any(|e| is_view(e, &Topic::Worktrees))
            && t.iter().any(|e| is_view(e, &Topic::Sessions))
    })
    .await;
    if weather {
        h.send(NetCmd::Subscribe(Topic::Weather));
    }
    let wt = demo::worktrees()[1].path.clone();
    h.send(NetCmd::Subscribe(Topic::panel(wt.clone())));
    // Whole, or every section of it: the live driver follows the sections.
    h.until("the panel", |t| {
        t.iter().any(|e| match e {
            NetEvent::View {
                topic: Topic::Panel { worktree, section },
                ..
            } => *worktree == wt && matches!(section, NetSection::Git | NetSection::Whole),
            _ => false,
        })
    })
    .await;
}

fn chrome_trace(kind: Daemons) -> Vec<NetEvent> {
    let daemon = scripted(kind);
    let mut trace = Vec::new();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(daemon)));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        chrome_only(&h, false).await;
        h.settle().await;
        trace = h.trace.borrow().clone();
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    trace
}

fn chrome_widget_trace(kind: Daemons, pr_unavailable: bool) -> Vec<NetEvent> {
    let daemon = scripted_with_pr_unavailable(kind, pr_unavailable);
    let mut trace = Vec::new();
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        chrome_only(&h, true).await;
        h.until("sidebar snapshot", |trace| {
            trace.iter().any(|event| is_view(event, &Topic::Sidebar))
        })
        .await;
        h.until("weather snapshot", |trace| {
            trace.iter().any(|event| is_view(event, &Topic::Weather))
        })
        .await;
        let wt = demo::worktrees()[1].path.clone();
        h.until("all panel section snapshots", |trace| {
            [NetSection::Git, NetSection::Pr, NetSection::Ci]
                .into_iter()
                .all(|section| {
                    trace.iter().any(|event| {
                        matches!(event,
                            NetEvent::View {
                                topic: Topic::Panel { worktree, section: actual },
                                ..
                            } if *worktree == wt && *actual == section
                        )
                    })
                })
        })
        .await;
        h.settle().await;
        trace = h.trace.borrow().clone();
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    trace
}

#[test]
fn the_stream_and_the_poll_path_build_the_same_app_model_from_the_same_data() {
    let stream = app_from(&chrome_trace(Daemons::Stream));
    let poll = app_from(&chrome_trace(Daemons::Old));
    assert!(!stream.rows.is_empty());
    assert_eq!(stream.rows, poll.rows, "the sidebar");
    assert_eq!(stream.worktrees, poll.worktrees);
    assert_eq!(stream.sessions, poll.sessions);
    let wt = demo::worktrees()[1].path.clone();
    // What the zone draws: the data, or the short state (the detail of a
    // "not configured" is never shown, and the two paths word it differently).
    let shape = |p: Option<&crate::app::PanelState>| match p {
        Some(crate::app::PanelState::Ready(d)) => (
            d.git.clone().map_err(|e| e.kind),
            d.pr.clone().map_err(|e| e.kind),
            d.ci.clone().map_err(|e| e.kind),
        ),
        other => panic!("the panel did not arrive: {other:?}"),
    };
    assert_eq!(
        shape(stream.panel.get(&wt)),
        shape(poll.panel.get(&wt)),
        "the panel sections read the same either way"
    );
}

#[test]
fn decoded_sidebar_panel_and_bar_snapshots_reach_app_state() {
    let trace = chrome_widget_trace(Daemons::StreamWithSidebar, true);
    let app = app_from(&trace);

    for topic in [Topic::Sidebar, Topic::Status, Topic::Weather] {
        assert!(
            trace.iter().any(|event| is_view(event, &topic)),
            "missing {topic} snapshot"
        );
    }
    let wt = demo::worktrees()[1].path.clone();
    for section in [NetSection::Git, NetSection::Pr, NetSection::Ci] {
        assert!(
            trace.iter().any(|event| matches!(event,
                NetEvent::View { topic: Topic::Panel { worktree, section: actual }, .. }
                    if *worktree == wt && *actual == section
            )),
            "missing {section:?} panel topic for {wt}"
        );
    }
    assert_eq!(
        app.daemon_status().map(|status| status.daemon_id.as_str()),
        Some("d1")
    );
    assert!(app.sidebar_detail_available());
    assert_eq!(
        app.sb
            .detail
            .as_ref()
            .and_then(|detail| detail.get(&wt))
            .map(|row| row.dirty),
        Some(2),
        "sidebar detail is drawn from its daemon topic"
    );
    assert_eq!(
        app.widget_chips()
            .into_iter()
            .find(|chip| chip.kind == crate::surfaces::widgets::Kind::Weather)
            .map(|chip| chip.text),
        Some("8°C partly cloudy".into()),
        "the bar widget is drawn from its daemon topic"
    );
    let Some(crate::app::PanelState::Ready(panel)) = app.panel.get(&wt) else {
        panic!("panel body did not reach the renderer");
    };
    assert_eq!(panel.git.as_ref().unwrap()[0].path, "a.rs");
    assert_eq!(
        panel.pr.as_ref().unwrap_err().kind,
        crate::net::PanelErrKind::Unavailable,
        "the unavailable PR section reaches app state as a real error"
    );
    assert_eq!(
        panel.pr.as_ref().unwrap_err().detail,
        "provider temporarily unavailable",
        "the PR error detail reaches app state"
    );
    assert_eq!(
        panel.ci.as_ref().unwrap_err().kind,
        crate::net::PanelErrKind::NotConfigured,
        "the CI section reaches app state"
    );
}

#[test]
fn the_demo_publishes_the_same_chrome_the_live_driver_does() {
    let mut demo_trace = Vec::new();
    run_local(async {
        let (h, crx, sink) = harness();
        let driver = tokio::task::spawn_local(demo::run(crx, sink));
        chrome_only(&h, false).await;
        h.settle().await;
        demo_trace = h.trace.borrow().clone();
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    // The demo plays a daemon with `sidebar.v1` and so also publishes the
    // `sidebar` topic; the fake daemon behind the live driver does not. The rows
    // are compared as the roster alone draws them.
    assert!(
        demo_trace.iter().any(|e| matches!(
            e,
            NetEvent::View {
                topic: Topic::Sidebar,
                ..
            }
        )),
        "the demo publishes the sidebar topic"
    );
    let roster_only: Vec<NetEvent> = demo_trace
        .iter()
        .filter(|e| {
            !matches!(
                e,
                NetEvent::View {
                    topic: Topic::Sidebar,
                    ..
                }
            )
        })
        .cloned()
        .collect();
    let demo_app = app_from(&roster_only);
    let live_app = app_from(&chrome_trace(Daemons::Stream));
    assert_eq!(demo_app.rows, live_app.rows);
    assert_eq!(demo_app.worktrees, live_app.worktrees);
    // Both numbered their topics and none shipped an unversioned body.
    for e in &demo_trace {
        if let NetEvent::View { rev, epoch, .. } = e {
            assert!(*rev >= 1 && *epoch >= 1, "{e:?}");
        }
    }
    assert!(demo_trace.iter().any(|e| matches!(
        e,
        NetEvent::View {
            topic: Topic::Status,
            body: ViewBody::Status(_),
            ..
        }
    )));
}

/// The sessions every `sessions` body in `trace` listed last.
fn last_roster(trace: &[NetEvent]) -> Vec<String> {
    trace
        .iter()
        .rev()
        .find_map(|e| match e {
            NetEvent::View {
                topic: Topic::Sessions,
                body: ViewBody::Sessions(s),
                ..
            } => Some(s.iter().map(|i| i.id.clone()).collect()),
            _ => None,
        })
        .unwrap_or_default()
}

#[test]
fn a_lost_view_frame_is_repaired_by_a_resubscribe_and_stale_data_never_wins() {
    let daemon = scripted(Daemons::Stream);
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        h.until("the first roster", |t| {
            t.iter().any(|e| is_view(e, &Topic::Sessions))
        })
        .await;
        let before = last_roster(&h.trace.borrow());
        assert_eq!(before.len(), demo::sessions().len());
        // The daemon's roster changes, but the frame announcing it is lost; the
        // next change's delta is based on a revision the client never saw.
        {
            let mut st = d.0.lock().unwrap();
            st.sessions.push(SessionInfo {
                id: "lost-1".into(),
                program: "sh".into(),
                ..Default::default()
            });
            *st.view_revs.entry("sessions".into()).or_insert(1) += 1;
            st.sessions.push(SessionInfo {
                id: "seen-2".into(),
                program: "sh".into(),
                ..Default::default()
            });
            st.changed("sessions");
        }
        h.until("the repaired roster", |t| {
            last_roster(t).iter().any(|s| s == "seen-2")
        })
        .await;
        let after = last_roster(&h.trace.borrow());
        assert!(
            after.iter().any(|s| s == "lost-1"),
            "the resnapshot carries what the lost frame announced: {after:?}"
        );
        assert_eq!(after.len(), before.len() + 2);
        // The app that heard all of it shows the whole roster.
        let app = app_from(&h.trace.borrow());
        assert_eq!(app.sessions.len(), before.len() + 2);
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

/// Frames the scripted daemon pushes on its own: a gap in the output.
#[test]
fn a_gap_in_the_output_resyncs_keeps_scrollback_and_says_so() {
    let daemon = Daemon(Arc::new(Mutex::new(State {
        sessions: demo::sessions(),
        ..State::default()
    })));
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        let term = PaneTerm::new(4, 20);
        h.send(NetCmd::Open {
            pane: 1,
            term: term.clone(),
            worktree: None,
            rows: 4,
            cols: 20,
            kind: OpenKind::Shell,
        });
        h.until("attached", |t| {
            t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::PaneStatus {
                        pane: 1,
                        status: PaneStatus::Attached { .. }
                    }
                )
            })
        })
        .await;
        let inject = |f: EventFrame| {
            let st = d.0.lock().unwrap();
            let tx = st.attach_txs.last().expect("an attach");
            tx.unbounded_send(WsIncoming::Binary(f.encode())).unwrap();
        };
        let session = d.0.lock().unwrap().attaches.last().unwrap().0.clone();
        // Enough output to push lines into history.
        let mut lines = String::new();
        for i in 0..12 {
            lines.push_str(&format!("line{i}\r\n"));
        }
        inject(EventFrame::PaneDelta {
            session: session.clone(),
            seq: 2,
            bytes: lines.into_bytes(),
        });
        h.until("history", |_| term.lock().history_len() > 0).await;
        let history = term.lock().history_len();
        // The gap: a stale delta the client must drop, then the fresh screen.
        inject(EventFrame::Lagged { missed: 7 });
        inject(EventFrame::PaneDelta {
            session: session.clone(),
            seq: 3,
            bytes: b"STALE".to_vec(),
        });
        inject(EventFrame::PaneSnapshot {
            session,
            seq: 9,
            cols: 20,
            rows: 4,
            bytes: b"RESYNCED".to_vec(),
        });
        h.until("the resync notice", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::Notice(n) if n.contains("resynced")))
        })
        .await;
        let notices: Vec<String> = h
            .trace
            .borrow()
            .iter()
            .filter_map(|e| {
                if let NetEvent::Notice(n) = e {
                    Some(n.clone())
                } else {
                    None
                }
            })
            .collect();
        assert!(
            notices.iter().any(|n| n.contains("missed 7")),
            "{notices:?}"
        );
        let text = screen(&term);
        assert!(
            text.contains("RESYNCED"),
            "the fresh snapshot is applied:\n{text}"
        );
        assert!(
            !text.contains("STALE"),
            "a delta from inside the gap is never applied"
        );
        assert_eq!(
            term.lock().history_len(),
            history,
            "scrollback survives the resync"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

// ---- robustness: reconnects and frames from a newer daemon ----------------

/// A length-delimited frame with a tag this build does not know.
fn unknown_frame(tag: u8, payload: &[u8]) -> WsIncoming {
    let mut v = vec![tag];
    v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    v.extend_from_slice(payload);
    WsIncoming::Binary(v)
}

fn attached_count(t: &[NetEvent]) -> usize {
    t.iter()
        .filter(|e| {
            matches!(
                e,
                NetEvent::PaneStatus {
                    pane: 1,
                    status: PaneStatus::Attached { .. }
                }
            )
        })
        .count()
}

fn open_shell(h: &Harness, term: &Arc<PaneTerm>, rows: u16, cols: u16) {
    h.send(NetCmd::Open {
        pane: 1,
        term: term.clone(),
        worktree: None,
        rows,
        cols,
        kind: OpenKind::Shell,
    });
}

/// What the user typed reaches the PTY once, in order, across a dropped
/// attach; and the reconnect resizes nothing by itself.
#[test]
fn a_reconnecting_attach_sends_each_keystroke_once_and_no_resize_of_its_own() {
    let daemon = scripted(Daemons::Stream);
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        let term = PaneTerm::new(4, 20);
        open_shell(&h, &term, 4, 20);
        h.until("attached", |t| attached_count(t) == 1).await;
        h.send(NetCmd::Resize {
            pane: 1,
            rows: 30,
            cols: 100,
        });
        h.send(NetCmd::Input {
            pane: 1,
            bytes: b"before".to_vec(),
        });
        for _ in 0..2500 {
            let ready = {
                let st = d.0.lock().unwrap();
                st.inputs == b"before" && !st.resizes.is_empty()
            };
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(d.0.lock().unwrap().inputs, b"before");
        // The connection drops.
        {
            let st = d.0.lock().unwrap();
            st.attach_txs
                .last()
                .expect("an attach")
                .unbounded_send(WsIncoming::Closed {
                    clean: false,
                    reason: "reset".into(),
                })
                .unwrap();
        }
        h.until("the pane knows it is reconnecting", |t| {
            t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::PaneStatus {
                        pane: 1,
                        status: PaneStatus::Reconnecting(_)
                    }
                )
            })
        })
        .await;
        h.send(NetCmd::Input {
            pane: 1,
            bytes: b"gap".to_vec(),
        });
        h.until("attached again", |t| attached_count(t) >= 2).await;
        for _ in 0..2500 {
            if d.0.lock().unwrap().inputs == b"beforegap" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        h.settle().await;
        {
            let st = d.0.lock().unwrap();
            assert_eq!(
                st.inputs, b"beforegap",
                "what predates the drop is not replayed; what was typed during it arrives once, in order"
            );
            assert_eq!(
                st.resizes,
                [(30, 100)],
                "the reconnect sent no resize message of its own"
            );
            assert_eq!(st.attaches.len(), 2, "{:?}", st.attaches);
            assert_eq!(
                (st.attaches[1].1, st.attaches[1].2),
                (30, 100),
                "it re-attaches at the geometry the pane last asked for, not a stale one"
            );
        }
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

/// A frame tag a newer daemon added, on an attach and on the view stream, and
/// a view topic this build has never heard of: none of them ends a stream.
#[test]
fn an_unknown_frame_or_view_topic_does_not_end_a_pane_or_the_view_stream() {
    let daemon = scripted(Daemons::Stream);
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        h.until("the roster", |t| {
            t.iter().any(|e| is_view(e, &Topic::Sessions))
        })
        .await;
        let term = PaneTerm::new(4, 20);
        open_shell(&h, &term, 4, 20);
        h.until("attached", |t| attached_count(t) == 1).await;
        let session = d.0.lock().unwrap().attaches.last().unwrap().0.clone();

        // The attach: an unknown frame, then ordinary output.
        {
            let st = d.0.lock().unwrap();
            let tx = st.attach_txs.last().expect("an attach");
            tx.unbounded_send(unknown_frame(200, b"{\"future\":true}"))
                .unwrap();
            tx.unbounded_send(WsIncoming::Binary(
                EventFrame::PaneDelta {
                    session,
                    seq: 2,
                    bytes: b"still alive".to_vec(),
                }
                .encode(),
            ))
            .unwrap();
        }
        for _ in 0..2500 {
            if screen(&term).contains("still alive") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(screen(&term).contains("still alive"), "{}", screen(&term));

        // The view stream: an unknown frame, a snapshot of a topic from the
        // future, then a real change that must still arrive.
        {
            let mut st = d.0.lock().unwrap();
            if let Some(tx) = st.view_tx.clone() {
                tx.unbounded_send(unknown_frame(201, b"{}")).unwrap();
            }
            st.send_view(EventFrame::ViewSnapshot {
                topic: "future-topic:x".into(),
                epoch: 1,
                incarnation: 1,
                rev: 1,
                schema: 1,
                stale: false,
                stale_since_ms: None,
                body: r#"{"anything":[1,2,3]}"#.into(),
            });
            st.sessions.push(SessionInfo {
                id: "after-the-unknown".into(),
                program: "sh".into(),
                ..Default::default()
            });
            st.changed("sessions");
        }
        h.until("a roster change after the unknown frames", |t| {
            last_roster(t).iter().any(|s| s == "after-the-unknown")
        })
        .await;
        h.settle().await;
        {
            let trace = h.trace.borrow();
            assert!(
                !trace.iter().any(|e| matches!(
                    e,
                    NetEvent::PaneStatus {
                        status: PaneStatus::Error(_) | PaneStatus::Reconnecting(_),
                        ..
                    }
                ) || matches!(
                    e,
                    NetEvent::Conn(crate::net::ConnState::Failed(_))
                )),
                "no stream failed: {trace:#?}"
            );
        }
        assert_eq!(
            d.0.lock().unwrap().view_attempts,
            1,
            "the view socket was never reopened"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

/// After the view socket drops, only the topics the app still follows are
/// subscribed again.
#[test]
fn a_reconnected_view_stream_resubscribes_only_what_the_app_still_follows() {
    let daemon = scripted(Daemons::Stream);
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        h.until("the roster", |t| {
            t.iter().any(|e| is_view(e, &Topic::Sessions))
        })
        .await;
        h.send(NetCmd::Subscribe(Topic::Usage));
        h.send(NetCmd::Subscribe(Topic::Weather));
        for _ in 0..2500 {
            let t = d.0.lock().unwrap().view_topics.clone();
            if t.contains("usage") && t.contains("weather") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        h.send(NetCmd::Unsubscribe(Topic::Weather));
        for _ in 0..2500 {
            if !d.0.lock().unwrap().view_topics.contains("weather") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let before = d.0.lock().unwrap().view_topics.clone();
        assert!(
            before.contains("usage") && !before.contains("weather"),
            "{before:?}"
        );
        // Drop the socket.
        {
            let st = d.0.lock().unwrap();
            st.view_tx
                .as_ref()
                .expect("a view socket")
                .unbounded_send(WsIncoming::Closed {
                    clean: false,
                    reason: "reset".into(),
                })
                .unwrap();
        }
        for _ in 0..2500 {
            let back = {
                let st = d.0.lock().unwrap();
                st.view_attempts >= 2 && st.view_topics.contains("sessions")
            };
            if back {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        h.settle().await;
        let after = d.0.lock().unwrap().view_topics.clone();
        let attempts = d.0.lock().unwrap().view_attempts;
        assert!(attempts >= 2, "the socket was reopened");
        assert_eq!(
            after, before,
            "the same topics, and not the one the app stopped following"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

// ---- the drawer's launches, through the real driver --------------------------

use crate::actions::UiAction;
use crate::app::drawer_ops::DRAWER_PANE;
use crate::app::{App, Effect, UiEvent};
use crate::net::ToolKind;

fn drawer_wired_app() -> App {
    let mut app = App::new(crate::theme::Theme::default(), true);
    app.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    app.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    app
}

/// Send what the app asked of the driver.
fn send_nets(h: &Harness, fx: Vec<Effect>) {
    for e in fx {
        if let Effect::Net(c) = e {
            h.send(c);
        }
    }
}

/// Move everything the driver reported into the app.
fn feed(app: &mut App, h: &Harness) -> Vec<Effect> {
    h.drain();
    let events: Vec<NetEvent> = std::mem::take(&mut *h.trace.borrow_mut());
    let mut fx = Vec::new();
    for ev in events {
        fx.extend(app.update(UiEvent::Net(ev)));
    }
    fx
}

/// Run app and driver against each other until neither has anything to say.
async fn flush(app: &mut App, h: &Harness, mut fx: Vec<Effect>) {
    let mut quiet = 0;
    while quiet < 8 {
        let mut busy = !fx.is_empty();
        send_nets(h, std::mem::take(&mut fx));
        tokio::time::sleep(Duration::from_millis(3)).await;
        let more = feed(app, h);
        busy |= !more.is_empty();
        fx = more;
        quiet = if busy { 0 } else { quiet + 1 };
    }
}

fn open_cmds(fx: &[Effect]) -> Vec<(u64, ToolKind)> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Net(NetCmd::OpenDrawer { token, tool, .. }) => Some((*token, *tool)),
            _ => None,
        })
        .collect()
}

fn kills_of(d: &Daemon) -> Vec<String> {
    d.0.lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, _, _)| m == "DELETE")
        .map(|(_, r, _)| r.trim_start_matches("/v1/sessions/").to_owned())
        .collect()
}

/// A wired app showing the first demo worktree with the daemon's rosters in.
async fn drawer_scene(h: &Harness) -> App {
    let mut app = drawer_wired_app();
    flush(&mut app, h, Vec::new()).await;
    let fx = app.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    flush(&mut app, h, fx).await;
    app
}

/// Toggle the drawer and send its launch, returned here: the open is "in
/// flight", its answer not yet read by the app.
fn toggle_to_launch(app: &mut App, h: &Harness, action: UiAction) -> Vec<(u64, ToolKind)> {
    let fx = app.update(UiEvent::Action(action));
    let launches = open_cmds(&fx);
    send_nets(h, fx);
    launches
}

/// The shown worktree's drawer slot, as the model has it.
fn drawer_slot(app: &App) -> thegn_ui_core::session::DrawerSlot {
    app.session_model()
        .groups
        .iter()
        .find(|g| g.path.ends_with("merry-stream"))
        .map(|g| g.drawer.clone())
        .expect("the merry-stream group")
}

#[test]
fn the_driver_always_answers_a_drawer_open_even_when_the_pane_is_detached_at_once() {
    let daemon = scripted(Daemons::Stream);
    configure_tools(&daemon, &["yazi"]);
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        h.send(NetCmd::OpenDrawer {
            token: 7,
            worktree: "/home/demo/code/thegn/merry-stream".into(),
            rows: 20,
            cols: 80,
            tool: ToolKind::Yazi,
        });
        // The pane the launch was for is detached before the reply: the old
        // driver cancelled the open here and lost the session.
        h.send(NetCmd::Detach { pane: DRAWER_PANE });
        h.until("the open is answered", |t| {
            t.iter().any(|e| {
                matches!(e, NetEvent::DrawerOpened { token: 7, result: Ok(id) } if id == "live-1")
            })
        })
        .await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    assert_eq!(daemon.0.lock().unwrap().opened, 1);
}

#[test]
fn hiding_the_drawer_while_its_open_is_in_flight_ends_the_session_it_started() {
    let daemon = scripted(Daemons::Stream);
    configure_tools(&daemon, &["yazi"]);
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        let mut app = drawer_scene(&h).await;
        let launched = toggle_to_launch(&mut app, &h, UiAction::ToggleFilesDrawer);
        assert_eq!(launched.len(), 1, "one launch is in flight");
        // Hide it before the reply is read.
        let fx = app.update(UiEvent::Action(UiAction::ToggleFilesDrawer));
        flush(&mut app, &h, fx).await;
        let slot = drawer_slot(&app);
        assert!(
            !slot.open && slot.session.is_none(),
            "nothing is recorded for a launch nobody waits for"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    assert_eq!(daemon.0.lock().unwrap().opened, 1);
    assert_eq!(kills_of(&daemon), ["live-1"], "the stray session is ended");
}

#[test]
fn a_late_answer_from_the_previous_occupant_is_killed_and_the_current_launch_is_recorded() {
    let daemon = scripted(Daemons::Stream);
    configure_tools(&daemon, &["yazi", "lazygit"]);
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        let mut app = drawer_scene(&h).await;
        let first = toggle_to_launch(&mut app, &h, UiAction::ToggleFilesDrawer);
        assert_eq!(first[0].1, ToolKind::Yazi);
        h.until("the yazi launch reached the daemon", |_| {
            daemon.0.lock().unwrap().opened == 1
        })
        .await;
        // Cycle to lazygit before the first answer is read.
        let fx = app.update(UiEvent::Action(UiAction::CycleDrawer));
        flush(&mut app, &h, fx).await;
        let slot = drawer_slot(&app);
        assert_eq!(slot.occupant.as_deref(), Some("tool:lazygit"));
        assert_eq!(
            slot.session.as_deref(),
            Some("live-2"),
            "the lazygit launch is the one recorded, not the yazi one"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    let st = daemon.0.lock().unwrap();
    assert_eq!(st.opened, 2);
    drop(st);
    let kills = kills_of(&daemon);
    assert_eq!(kills, ["live-1"], "only the stale session was ended");
}

#[test]
fn every_kill_names_a_session_this_clients_own_launch_returned_and_a_double_kill_is_harmless() {
    let daemon = scripted(Daemons::Stream);
    configure_tools(&daemon, &["yazi"]);
    let d = daemon.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver =
            tokio::task::spawn_local(live::run(client, crx, sink, live::Programs::remote()));
        let mut app = drawer_scene(&h).await;
        toggle_to_launch(&mut app, &h, UiAction::ToggleFilesDrawer);
        let fx = app.update(UiEvent::Action(UiAction::ToggleFilesDrawer));
        flush(&mut app, &h, fx).await;
        // The same session ended twice more: the second and third find it gone.
        h.send(NetCmd::Kill {
            session: "live-1".into(),
        });
        h.send(NetCmd::Kill {
            session: "live-1".into(),
        });
        h.settle().await;
        h.send(NetCmd::Refresh);
        h.until("the driver is still serving", |t| {
            t.iter().any(|e| matches!(e, NetEvent::View { .. }))
        })
        .await;
        assert!(
            !h.trace
                .borrow()
                .iter()
                .any(|e| matches!(e, NetEvent::Notice(n) if n.contains("kill live-1"))),
            "a session that is already gone is not an error"
        );
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    let launched: Vec<String> = (1..=daemon.0.lock().unwrap().opened)
        .map(|n| format!("live-{n}"))
        .collect();
    let kills = kills_of(&daemon);
    assert!(!kills.is_empty());
    assert!(
        kills.iter().all(|k| launched.contains(k)),
        "{kills:?} not all from {launched:?}"
    );
}
