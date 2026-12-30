//! Transport parity: one script of calls, run against both transports of the
//! same service, must give identical results, identical frames and identical
//! audit records.
//!
//! - **in-process**: a hosted service called directly;
//! - **socket**: a second, fresh hosted service served on a real unix socket in
//!   the isolated state root (the listener the in-process host binds for the
//!   panes it owns), reached through [`ControlClient`] like any local client.
//!
//! Both start from the same empty state, so the transcripts are comparable
//! line by line. Every session the script opens is killed and every service is
//! shut down (which joins its session actors), so no child outlives a test.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thegn_core::control::{ScopeSet, TokenKind};
use thegn_core::control_wire::{EventFrame, FeedFilter};
use thegn_core::view::TopicId;
use thegn_svc::control::{
    ActionInvokeReq, AttachKind, BindingsQuery, CiCancelReq, CiRerunReq, CiRerunScope,
    CiTriggerReq, ControlErrorCode, ForwardAddReq, ForwardRemoveReq, GitDiffQuery, GitDiscardFile,
    GitDiscardReq, GitStageHunk, GitStageLinesReq, GitStageTarget, GitSyncOp, GitSyncReq,
    GitUnstageReq, InfoQuery, LaunchOpenReq, OpenSpec, PlacementInspectQuery, PoolTargetReq,
    PrQueueAddReq, PrQueueRefreshReq, ShareStartReq, ShareStopReq, SidebarReorderReq,
    WaitCondition, WorkspaceAddReq, WorkspaceRemoveReq, WorktreeRemoveReq, WorktreeRenameReq,
};

use super::fixture::{CountingWaker, hosted, hosted_with_scopes};
use super::*;
use crate::testenv::IsolatedState;

const STEP: Duration = Duration::from_secs(20);

async fn within<T>(what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(STEP, work)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

async fn frame(stream: &mut ControlStream) -> EventFrame {
    match within("a frame", stream.next()).await {
        Next::Frame(frame) => frame,
        other => panic!("expected a frame, got {other:?}"),
    }
}

/// Read frames until `done` accepts one; return that frame.
async fn until(
    stream: &mut ControlStream,
    what: &str,
    mut done: impl FnMut(&EventFrame) -> bool,
) -> EventFrame {
    within(what, async {
        loop {
            let next = frame(stream).await;
            if done(&next) {
                return next;
            }
        }
    })
    .await
}

/// Pane bytes (snapshot and deltas) accumulated until `needle` shows up.
async fn pane_text_until(stream: &mut ControlStream, seen: &mut String, needle: &str) {
    within(needle, async {
        while !seen.contains(needle) {
            match frame(stream).await {
                EventFrame::PaneSnapshot { bytes, .. } | EventFrame::PaneDelta { bytes, .. } => {
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                }
                _ => {}
            }
        }
    })
    .await;
}

fn greeting(frame: &EventFrame) -> String {
    let EventFrame::Hello(hello) = frame else {
        panic!("a stream opens with Hello, got {frame:?}");
    };
    format!(
        "hello proto={} server={:?} scopes={:?} features={:?}",
        hello.proto, hello.server, hello.scopes, hello.features
    )
}

/// The observable result of one refused call: its stable code and message.
fn refusal(error: &HandleError) -> String {
    match error {
        HandleError::Api { code, message } => format!("{code} {message:?}"),
        HandleError::Transport(error) => {
            panic!("expected a typed refusal, got transport: {error:#}")
        }
    }
}

/// The script. Every line pushed is something a frontend can observe; none
/// carries an id, a timestamp or a pid that legitimately differs per run.
async fn script(h: &ControlHandle) -> Vec<String> {
    let mut t: Vec<String> = Vec::new();

    // --- reads on an empty service -----------------------------------------
    t.push(format!(
        "actions: {}",
        h.actions().await.unwrap().actions.len()
    ));
    t.push(format!(
        "launch.catalog: {} entries",
        h.launch_catalog().await.unwrap().entries.len()
    ));
    let opened = h
        .invoke_action(ActionInvokeReq {
            id: "new-terminal".into(),
            worktree: None,
            session: None,
            path: None,
            args: serde_json::to_value(OpenSpec {
                argv: vec!["sh".into()],
                rows: 24,
                cols: 80,
                ..Default::default()
            })
            .unwrap(),
            remote_composed: false,
        })
        .await
        .unwrap();
    let session = opened
        .result
        .get("id")
        .and_then(serde_json::Value::as_str)
        .expect("new-terminal result session id");
    h.kill(session).await.unwrap();
    t.push("actions.invoke Session: opened-and-killed".into());
    h.invoke_action(ActionInvokeReq {
        id: "mark-all-read".into(),
        worktree: None,
        session: None,
        path: None,
        args: serde_json::json!({}),
        remote_composed: false,
    })
    .await
    .unwrap();
    t.push("actions.invoke Catalog notify.mark_all_read: ok".into());
    t.push(format!("sessions: {}", h.sessions().await.unwrap().len()));
    t.push(format!("worktrees: {}", h.worktrees().await.unwrap().len()));
    let pr_queue = h.pr_queue_list("/repo").await.unwrap();
    t.push(format!(
        "pr_queue.list: configured={} rows={} truncated={}",
        pr_queue.configured,
        pr_queue.rows.len(),
        pr_queue.truncated
    ));

    // The PR queue writes and the Info read refuse an unregistered target with
    // the same stable code on both transports, before any forge or git call.
    t.push(format!(
        "pr_queue.add of an unregistered worktree: {}",
        refusal(
            &h.pr_queue_add(PrQueueAddReq {
                worktree: "/not/registered".into(),
                pr: None
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "pr_queue.refresh of an unregistered repo: {}",
        refusal(
            &h.pr_queue_refresh(PrQueueRefreshReq {
                repo: "/not/registered".into()
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "info.get of an unregistered worktree: {}",
        refusal(
            &h.info_get(InfoQuery {
                workspace: None,
                worktree: Some("/not/registered".into())
            })
            .await
            .unwrap_err()
        )
    ));

    // --- errors carry the stable code, whatever the transport ---------------
    t.push(format!(
        "snapshot of a missing session: {}",
        refusal(&h.snapshot("nope").await.unwrap_err())
    ));
    t.push(format!(
        "launch.open of an unregistered worktree: {}",
        refusal(
            &h.launch_open(LaunchOpenReq {
                id: "agent:unknown".into(),
                worktree: "/not/registered".into(),
                rows: 24,
                cols: 80,
                env: Vec::new(),
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "kill of a missing session: {}",
        refusal(&h.kill("nope").await.unwrap_err())
    ));
    t.push(format!(
        "input to a missing session: {}",
        refusal(&h.send_input("nope", vec![b'x']).await.unwrap_err())
    ));
    t.push(format!(
        "oversized resize: {}",
        refusal(&h.resize("nope", 1001, 80).await.unwrap_err())
    ));
    t.push(format!(
        "oversized open: {}",
        refusal(
            &h.open(OpenSpec {
                argv: vec!["sh".into()],
                rows: 2000,
                cols: 80,
                ..Default::default()
            })
            .await
            .unwrap_err()
        )
    ));
    // The refusal of an attach is reported with its stable code and the session
    // it named, whatever the transport: over the socket it is the typed
    // `{"error","code"}` frame, so both transports must print the same line.
    let refused = h
        .attach(AttachRequest {
            session: "nope".into(),
            client_id: "parity".into(),
            kind: AttachKind::Interactive,
            rows: 24,
            cols: 80,
            history: false,
        })
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(refused.to_string().contains("nope"), "{refused}");
    t.push(format!(
        "attach to a missing session: {}",
        refusal(&refused)
    ));

    // --- the catalog rows behind the TUI's own actions ----------------------
    // The same refusal, from the same service code, on both transports: each
    // names an unregistered or malformed target, so the script needs no repo.
    t.push(format!(
        "workspaces: {}",
        h.workspaces().await.unwrap().len()
    ));
    t.push(format!(
        "workspace add of a relative path: {}",
        refusal(
            &h.workspace_add(WorkspaceAddReq {
                path: "relative/dir".into()
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "workspace remove of an unknown one: {}",
        refusal(
            &h.workspace_remove(WorkspaceRemoveReq {
                repo: "/not/a/workspace".into()
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "git sync of an unregistered worktree: {}",
        refusal(
            &h.git_sync(GitSyncReq {
                worktree: "/not/registered".into(),
                op: GitSyncOp::Fetch
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "git diff of an unregistered worktree: {}",
        refusal(
            &h.git_diff(GitDiffQuery {
                worktree: "/not/registered".into(),
                ..Default::default()
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "git diff with an option for a base: {}",
        refusal(
            &h.git_diff(GitDiffQuery {
                worktree: "/not/registered".into(),
                base: Some("--output=x".into()),
                ..Default::default()
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "git unstage of an unregistered worktree: {}",
        refusal(
            &h.git_unstage(GitUnstageReq {
                worktree: "/not/registered".into(),
                paths: vec!["file.txt".into()],
                all: false,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "git discard of an unregistered worktree: {}",
        refusal(
            &h.git_discard(GitDiscardReq {
                worktree: "/not/registered".into(),
                files: vec![GitDiscardFile {
                    path: "file.txt".into(),
                    untracked: false,
                    expected_blob: "0123456789012345678901234567890123456789".into(),
                }],
                confirm: "discard".into(),
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "git stage lines of an unregistered worktree: {}",
        refusal(
            &h.git_stage_lines(GitStageLinesReq {
                worktree: "/not/registered".into(),
                path: "file.txt".into(),
                target: GitStageTarget::Unstaged,
                diff_id: "0".repeat(64),
                hunks: vec![GitStageHunk {
                    index: 0,
                    lines: None
                }],
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "ci rerun rejects malformed run ids: {}",
        refusal(
            &h.ci_rerun(CiRerunReq {
                worktree: "/not/registered".into(),
                run_id: "--bad".into(),
                scope: CiRerunScope::All,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "ci cancel rejects malformed run ids: {}",
        refusal(
            &h.ci_cancel(CiCancelReq {
                worktree: "/not/registered".into(),
                run_id: "--bad".into(),
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "ci trigger rejects a malformed workflow selector: {}",
        refusal(
            &h.ci_trigger(CiTriggerReq {
                worktree: "/not/registered".into(),
                workflow: "--bad".into(),
                inputs: Vec::new(),
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "share start for an unregistered worktree: {}",
        refusal(
            &h.shares_start(ShareStartReq {
                worktree: "/not/registered".into(),
                port: 3000,
                reach: None,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "share stop for an unregistered worktree: {}",
        refusal(
            &h.shares_stop(ShareStopReq {
                worktree: "/not/registered".into(),
                port: None,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "forward add for an unregistered worktree: {}",
        refusal(
            &h.forwards_add(ForwardAddReq {
                worktree: "/not/registered".into(),
                container_port: 3000,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "forward remove for an unregistered worktree: {}",
        refusal(
            &h.forwards_remove(ForwardRemoveReq {
                worktree: "/not/registered".into(),
                container_port: 3000,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "placement inspect of an unregistered worktree: {}",
        refusal(
            &h.placement_inspect(PlacementInspectQuery {
                worktree: "/not/registered".into(),
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "bindings of an unregistered worktree: {}",
        refusal(
            &h.bindings_list(BindingsQuery {
                worktree: "/not/registered".into(),
                provider: None,
                account: None,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "binding set on an unregistered worktree: {}",
        refusal(
            &h.bindings_set(thegn_svc::control::BindingSetReq {
                worktree: "/not/registered".into(),
                kind: thegn_svc::control::BindingKind::Bundle,
                provider: None,
                name: None,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "connection action on an unregistered worktree: {}",
        refusal(
            &h.connections_act(thegn_svc::control::ConnectionActionReq {
                worktree: "/not/registered".into(),
                provider: "claude".into(),
                account: "work".into(),
                client: "claude".into(),
                owner_kind: thegn_svc::control::ConnectionOwnerKind::Provider,
                owner: "agent-accounts".into(),
                scope: "credential home".into(),
                capabilities: vec!["agent:login".into()],
                action: thegn_svc::control::ConnectionAction::Disconnect,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "worktree remove of an unregistered one: {}",
        refusal(
            &h.worktree_remove(WorktreeRemoveReq {
                worktree: "/not/registered".into(),
                delete_files: false,
                force: false
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "worktree rename of an unregistered one: {}",
        refusal(
            &h.worktree_rename(WorktreeRenameReq {
                worktree: "/not/registered".into(),
                to: "x".into()
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "sidebar reorder of an unknown workspace: {}",
        refusal(
            &h.sidebar_reorder(SidebarReorderReq::Workspace {
                repo: "/not/a/workspace".into(),
                before: None,
                direction: None,
            })
            .await
            .unwrap_err()
        )
    ));
    t.push(format!(
        "pool target of an unregistered worktree: {}",
        refusal(
            &h.pool_target_adjust(PoolTargetReq {
                worktree: "/not/registered".into(),
                delta: 1
            })
            .await
            .unwrap_err()
        )
    ));
    h.notify_mark_read(1).await.unwrap();
    h.notify_mark_all_read(None).await.unwrap();
    t.push("notifications: marked one and all read".into());
    // Main answers an unknown pairing id with not_found on both verbs; the
    // transcript pins that both transports refuse it the same way.
    let outcome = |r: Result<(), HandleError>| match r {
        Ok(()) => "ok".to_owned(),
        Err(e) => refusal(&e),
    };
    t.push(format!(
        "pairings: approve unknown: {}",
        outcome(h.pairing_approve("no-such-pairing").await.map(|_| ()))
    ));
    t.push(format!(
        "pairings: revoke unknown: {}",
        outcome(h.pairing_revoke("no-such-pairing").await.map(|_| ()))
    ));

    // --- the event feed is greeted and then reports the open ----------------
    let mut events = h.events(FeedFilter::default()).await.unwrap();
    t.push(format!("events: {}", greeting(&frame(&mut events).await)));

    // --- open ---------------------------------------------------------------
    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let info = h
        .open(OpenSpec {
            argv: vec![sh, "-c".into(), "printf READY; exec cat".into()],
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .await
        .unwrap();
    let id = info.id.clone();
    t.push(format!(
        "open: program={} rows={} cols={} cwd={:?} worktree={:?} live={}",
        info.program,
        info.rows,
        info.cols,
        info.cwd,
        info.worktree,
        info.exited_at_ms.is_none()
    ));
    until(&mut events, "a session-list frame after the open", |f| {
        matches!(f, EventFrame::Sessions)
    })
    .await;
    t.push("events: sessions frame after open".into());
    let listed = h.sessions().await.unwrap();
    t.push(format!(
        "sessions after open: {} (the opened one: {})",
        listed.len(),
        listed
            .iter()
            .any(|s| s.id == id && s.exited_at_ms.is_none())
    ));

    // --- views --------------------------------------------------------------
    let mut views = h.views(&[TopicId::Sessions]).await.unwrap();
    t.push(format!("views: {}", greeting(&frame(&mut views).await)));
    let EventFrame::ViewSnapshot {
        topic,
        schema,
        body,
        ..
    } = until(&mut views, "the sessions snapshot", |f| {
        matches!(f, EventFrame::ViewSnapshot { .. })
    })
    .await
    else {
        unreachable!("filtered above");
    };
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    t.push(format!(
        "views: snapshot topic={topic} schema={schema} sessions={}",
        body["sessions"].as_array().map_or(0, Vec::len)
    ));
    let got = h.view_get(&TopicId::Sessions).await.unwrap();
    t.push(format!(
        "view_get: topic={} schema={} sessions={}",
        got.topic,
        got.schema,
        got.body["sessions"].as_array().map_or(0, Vec::len)
    ));
    t.push(format!(
        "view_get of an unknown topic: {}",
        refusal(&h.view_get(&TopicId::parse("nonsense")).await.unwrap_err())
    ));

    // --- attach: warm snapshot, output, input, resize ------------------------
    let mut pane = h
        .attach(AttachRequest {
            session: id.clone(),
            client_id: "parity".into(),
            kind: AttachKind::Interactive,
            rows: 24,
            cols: 80,
            history: false,
        })
        .await
        .unwrap();
    t.push(format!("attach: {}", greeting(&frame(&mut pane).await)));
    let mut text = String::new();
    let EventFrame::PaneSnapshot {
        session,
        rows,
        cols,
        bytes,
        ..
    } = frame(&mut pane).await
    else {
        panic!("Hello is followed by the warm snapshot");
    };
    assert_eq!(session, id);
    text.push_str(&String::from_utf8_lossy(&bytes));
    t.push(format!("attach: snapshot {rows}x{cols}"));
    pane_text_until(&mut pane, &mut text, "READY").await;
    t.push("attach: output seen".into());

    h.send_input(&id, b"ping\n".to_vec()).await.unwrap();
    pane_text_until(&mut pane, &mut text, "ping").await;
    t.push("input through the handle: echoed".into());
    pane.control()
        .send(StreamCommand::Input(b"pong\n".to_vec()))
        .await
        .unwrap();
    pane_text_until(&mut pane, &mut text, "pong").await;
    t.push("input through the stream: echoed".into());

    // A reconnect (no history) must not resize the shared terminal, whatever
    // size the reconnecting client now has (R8 O9, `attach-keep-size`).
    let mut reconnect = h
        .attach(AttachRequest {
            session: id.clone(),
            client_id: "parity-reconnect".into(),
            kind: AttachKind::Interactive,
            rows: 40,
            cols: 120,
            history: false,
        })
        .await
        .unwrap();
    greeting(&frame(&mut reconnect).await);
    let EventFrame::PaneSnapshot {
        rows: kept_rows,
        cols: kept_cols,
        ..
    } = frame(&mut reconnect).await
    else {
        panic!("Hello is followed by the warm snapshot");
    };
    assert_eq!(
        (kept_rows, kept_cols),
        (rows, cols),
        "a reconnect resized the PTY"
    );
    t.push(format!(
        "reconnect attach keeps the shared size: {kept_rows}x{kept_cols}"
    ));
    drop(reconnect);

    let mut observer = h
        .attach(AttachRequest {
            session: id.clone(),
            client_id: "parity-observer".into(),
            kind: AttachKind::Observer,
            rows: 24,
            cols: 80,
            history: false,
        })
        .await
        .unwrap();
    t.push(format!(
        "observer: {}",
        greeting(&frame(&mut observer).await)
    ));
    t.push(format!(
        "observer input: {:?}",
        observer
            .control()
            .try_send(StreamCommand::Input(b"x".to_vec()))
    ));
    drop(observer);

    within("the snapshot to show the typed input", async {
        loop {
            let snap = h.snapshot(&id).await.unwrap();
            let screen = String::from_utf8_lossy(&snap.bytes).into_owned();
            if screen.contains("READY") && screen.contains("ping") && screen.contains("pong") {
                t.push(format!(
                    "snapshot: {}x{} with the typed lines",
                    snap.rows, snap.cols
                ));
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    h.resize(&id, 30, 100).await.unwrap();
    pane.control()
        .send(StreamCommand::Resize { rows: 32, cols: 90 })
        .await
        .unwrap();
    within("the resizes to land", async {
        loop {
            let snap = h.snapshot(&id).await.unwrap();
            if (snap.rows, snap.cols) == (32, 90) {
                t.push("resize: handle then stream, last wins (32x90)".into());
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;

    // --- kill: the exit is a frame, then a clean end -------------------------
    h.kill(&id).await.unwrap();
    until(&mut pane, "the session exit on the attach", |f| {
        matches!(f, EventFrame::SessionExit { .. })
    })
    .await;
    t.push("kill: exit frame on the attach".into());
    t.push(format!(
        "kill: attach ends {:?}",
        within("the attach to end", pane.next()).await
    ));
    until(&mut events, "the session exit on the event feed", |f| {
        matches!(f, EventFrame::SessionExit { .. })
    })
    .await;
    t.push("kill: exit frame on the event feed, which stays open".into());

    within("the finished session to be listed", async {
        loop {
            let after = h.sessions().await.unwrap();
            if after.iter().any(|s| s.id == id && s.exited_at_ms.is_some()) {
                t.push("sessions after kill: the finished session is still listed".into());
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    h.kill(&id).await.unwrap();
    t.push("kill twice: ok".into());
    let outcome = h
        .wait(&id, WaitCondition::Exited, Some(2_000))
        .await
        .unwrap();
    t.push(format!("wait exited: matched={}", outcome.matched));

    // --- close the streams on purpose ----------------------------------------
    for (name, mut stream) in [("events", events), ("views", views)] {
        stream.control().send(StreamCommand::Close).await.unwrap();
        loop {
            if let Next::Ended(ended) = within("the stream to close", stream.next()).await {
                t.push(format!("{name}: closed {ended:?}"));
                break;
            }
        }
    }
    t
}

mod audit_capture {
    use super::*;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Metadata, Subscriber, span};

    pub(super) type Records = Arc<Mutex<Vec<BTreeMap<String, String>>>>;

    struct Fields(BTreeMap<String, String>);

    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }
    }

    /// Records only what `thegn::control::audit` emits.
    pub(super) struct AuditOnly(pub(super) Records);

    impl Subscriber for AuditOnly {
        fn enabled(&self, meta: &Metadata<'_>) -> bool {
            meta.target() == "thegn::control::audit"
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            if event.metadata().target() != "thegn::control::audit" {
                return;
            }
            let mut fields = Fields(BTreeMap::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }
}

/// Run the script on `h` and return its transcript and the audit records it
/// produced, in order. The subscriber is thread-local, and a `#[tokio::test]`
/// runtime is one thread, so the daemon-side handlers of the socket transport
/// are captured too.
async fn run_audited(h: &ControlHandle) -> (Vec<String>, Vec<BTreeMap<String, String>>) {
    let records: audit_capture::Records = Default::default();
    let _guard = tracing::subscriber::set_default(audit_capture::AuditOnly(records.clone()));
    let transcript = script(h).await;
    // A session id is minted per run; everything else must match exactly.
    let captured = records
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .map(|mut record| {
            if let Some(resource) = record.get_mut("resource")
                && resource.len() == 16
                && resource.bytes().all(|b| b.is_ascii_hexdigit())
            {
                *resource = "<session>".to_owned();
            }
            record
        })
        .collect();
    (transcript, captured)
}

#[tokio::test]
async fn one_script_gives_identical_results_frames_and_audit_on_both_transports() {
    let state = IsolatedState::new();
    let (in_process, _wake_a) = hosted(&state, "a");
    let (hosting, wake_b) = hosted(&state, "b");
    let socket = hosting.over_its_socket(wake_b).await;
    assert_eq!(in_process.transport_kind(), TransportKind::InProcess);
    assert_eq!(socket.transport_kind(), TransportKind::LocalSocket);

    let (direct, direct_audit) = run_audited(&in_process).await;
    let (wire, wire_audit) = run_audited(&socket).await;

    assert_eq!(
        direct, wire,
        "the two transports observed different things:\n{direct:#?}"
    );

    // Mutating calls are audited alike: same caller, capability, scope,
    // resource and outcome, in the same order.
    assert!(
        !direct_audit.is_empty(),
        "the script performs audited verbs"
    );
    for record in &direct_audit {
        assert_eq!(record["pairing_id"], "local");
        assert_eq!(record["label"], "local unix-socket peer");
    }
    assert_eq!(direct_audit, wire_audit);
    // …and a pure read is not audited on either.
    assert!(
        direct_audit
            .iter()
            .all(|r| r["capability"] != "sessions.list"),
        "reads are not audited: {direct_audit:?}"
    );

    in_process.shutdown().await;
    hosting.shutdown().await;
    assert!(
        in_process.hosted_service().sessions.lock().await.is_empty()
            && hosting.hosted_service().sessions.lock().await.is_empty(),
        "every session was reaped"
    );
}

#[tokio::test]
async fn the_control_socket_binds_on_the_first_open_and_is_unlinked_on_shutdown() {
    let state = IsolatedState::new();
    let (handle, _wake) = hosted(&state, "lazy");
    let socket = handle.hosted_control_socket().unwrap().to_path_buf();
    assert!(!handle.hosted_control_socket_bound().await);

    // Reads and event streams do not bind it.
    handle.sessions().await.unwrap();
    assert!(!handle.hosted_control_socket_bound().await);
    assert!(!socket.exists());

    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let info = handle
        .open(OpenSpec {
            argv: vec![sh, "-c".into(), "exec cat".into()],
            rows: 24,
            cols: 80,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(handle.hosted_control_socket_bound().await);
    assert!(socket.exists(), "THEGN_CONTROL_SOCKET names a bound socket");

    // A program in the pane would reach the same service through that socket.
    let waker: Arc<dyn Waker> = Arc::new(CountingWaker::default());
    let from_a_pane =
        ControlHandle::socket(ControlClient::new(ControlAddr::Unix(socket.clone())), waker);
    let seen = from_a_pane.sessions().await.unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].id, info.id);

    handle.shutdown().await;
    assert!(!socket.exists(), "shutdown unlinks the socket");
    assert!(!handle.hosted_control_socket_bound().await);
}

#[tokio::test]
async fn a_handle_from_a_selection_runs_calls_for_every_choice_that_needs_no_daemon() {
    let state = IsolatedState::new();
    let waker: Arc<dyn Waker> = Arc::new(NoWake);

    // In-process: the closure supplies the seed and the daemon closure never runs.
    let in_process = ControlHandle::from_choice(
        select_transport(&SelectInputs {
            caller: Caller::Tui,
            daemon_enabled: false,
            ..Default::default()
        })
        .unwrap(),
        waker.clone(),
        || super::fixture::seed(&state, "choice"),
        || async { panic!("no daemon is needed in-process") },
    )
    .await
    .unwrap();
    assert_eq!(in_process.transport_kind(), TransportKind::InProcess);
    assert!(in_process.sessions().await.unwrap().is_empty());

    // Local daemon: the caller's `ensure_daemon` result is wrapped, here a
    // client on a hosted service's socket.
    let (hosting, wake) = hosted(&state, "daemon");
    let via = hosting.over_its_socket(wake).await;
    let Transport::Socket(client) = &*via.transport else {
        unreachable!("over_its_socket returns a socket handle");
    };
    let client = client.clone();
    let local = ControlHandle::from_choice(
        select_transport(&SelectInputs {
            caller: Caller::Tui,
            daemon_enabled: true,
            ..Default::default()
        })
        .unwrap(),
        waker.clone(),
        || panic!("no in-process host is needed for a daemon"),
        || async move { Ok(client) },
    )
    .await
    .unwrap();
    assert_eq!(local.transport_kind(), TransportKind::LocalSocket);
    assert!(local.worktrees().await.unwrap().is_empty());

    // A failure to find or start the daemon is a transport error, not a panic.
    let failed = ControlHandle::from_choice(
        TransportChoice::LocalDaemon,
        waker.clone(),
        || panic!("no in-process host is needed for a daemon"),
        || async { Err(anyhow::anyhow!("no daemon")) },
    )
    .await
    .map(|_| ())
    .unwrap_err();
    assert!(matches!(failed, HandleError::Transport(_)));

    // Remote: no connection is made until a call is, and the transport is
    // reported as remote.
    let remote = ControlHandle::from_choice(
        select_transport(&SelectInputs {
            daemon_enabled: true,
            remote: Some(ControlAddr::HttpOrigin {
                origin: "http://127.0.0.1:9".into(),
                token: "tgc1_unused".into(),
            }),
            ..Default::default()
        })
        .unwrap(),
        waker,
        || panic!("no in-process host is needed for a remote"),
        || async { panic!("no local daemon is needed for a remote") },
    )
    .await
    .unwrap();
    assert_eq!(remote.transport_kind(), TransportKind::Remote);
    assert!(
        matches!(remote.sessions().await, Err(HandleError::Transport(_))),
        "an unreachable origin is a transport failure with no code"
    );

    in_process.shutdown().await;
    hosting.shutdown().await;
}

#[tokio::test]
async fn a_tui_session_open_uses_the_same_control_api_with_daemon_disabled_or_enabled() {
    let state = IsolatedState::new();
    let waker: Arc<dyn Waker> = Arc::new(NoWake);

    // Exercise the TUI's selected entry point with a disposable disabled-mode
    // profile. The enabled-mode fixture is reached through the same socket a
    // TUI would use after ensure_daemon finds or starts the local daemon.
    let mut disabled_seed = super::fixture::seed(&state, "tui-disabled");
    Arc::make_mut(&mut disabled_seed.config).daemon.enabled = false;
    let disabled = ControlHandle::from_choice(
        select_transport(&SelectInputs {
            caller: Caller::Tui,
            daemon_enabled: disabled_seed.config.daemon.enabled,
            ..Default::default()
        })
        .unwrap(),
        waker.clone(),
        || disabled_seed,
        || async { panic!("disabled mode must not start or connect to a daemon") },
    )
    .await
    .unwrap();

    let mut enabled_seed = super::fixture::seed(&state, "daemon-fixture");
    Arc::make_mut(&mut enabled_seed.config).daemon.enabled = true;
    let enabled_route = enabled_seed.config.daemon.enabled;
    let daemon_host = ControlHandle::in_process(enabled_seed, Arc::new(NoWake));
    daemon_host.try_bind().await;
    let daemon = daemon_host.over_its_socket(Arc::new(NoWake)).await;
    let Transport::Socket(client) = &*daemon.transport else {
        unreachable!("the enabled fixture is a local-socket service");
    };
    let client = client.clone();
    let enabled = ControlHandle::from_choice(
        select_transport(&SelectInputs {
            caller: Caller::Tui,
            daemon_enabled: enabled_route,
            ..Default::default()
        })
        .unwrap(),
        waker,
        || panic!("enabled mode must use the daemon service"),
        || async move { Ok(client) },
    )
    .await
    .unwrap();

    assert_eq!(disabled.transport_kind(), TransportKind::InProcess);
    assert_eq!(enabled.transport_kind(), TransportKind::LocalSocket);

    let sh = thegn_core::util::which_path("sh").unwrap_or_else(|| "/bin/sh".into());
    let spec = OpenSpec {
        argv: vec![sh, "-c".into(), "exec cat".into()],
        rows: 24,
        cols: 80,
        ..Default::default()
    };
    let local_session = disabled.open(spec.clone()).await.unwrap();
    let daemon_session = enabled.open(spec).await.unwrap();
    assert_ne!(local_session.id, daemon_session.id);
    for (name, handle, session) in [
        ("in-process", &disabled, &local_session.id),
        ("daemon socket", &enabled, &daemon_session.id),
    ] {
        let rows = handle.sessions().await.unwrap();
        assert!(
            rows.iter().any(|row| row.id == *session),
            "{name} returned a session id owned by the service"
        );
    }

    // Close through the API on both transports. UI teardown then has no
    // outstanding child to leave behind, matching the daemon fixture's kill.
    disabled.kill(&local_session.id).await.unwrap();
    enabled.kill(&daemon_session.id).await.unwrap();
    for (name, handle, session) in [
        ("in-process", &disabled, &local_session.id),
        ("daemon socket", &enabled, &daemon_session.id),
    ] {
        wait_for_exited_session(handle, session, name).await;
    }
    let disabled_socket = disabled.hosted_control_socket().unwrap().to_path_buf();
    assert!(disabled.hosted_control_socket_bound().await);
    disabled.shutdown().await;
    assert!(
        !disabled_socket.exists(),
        "disabled TUI service unlinks its listener on exit"
    );
    daemon_host.shutdown().await;
}

#[tokio::test]
async fn production_tui_startup_uses_local_default_and_scoped_loopback_remote() {
    use thegn_core::store::ControlStore;

    let state = IsolatedState::new();
    let waker: Arc<dyn Waker> = Arc::new(NoWake);

    // No origin follows the ordinary local in-process TUI path.
    let mut cfg = thegn_core::config::Config::default();
    cfg.daemon.enabled = false;
    let local = open_for_tui_with_inputs(&cfg, waker.clone(), None)
        .await
        .unwrap();
    assert_eq!(local.transport_kind(), TransportKind::InProcess);
    assert!(local.sessions().await.unwrap().is_empty());
    local.shutdown().await;

    // Build a reachable serve-style HTTP listener around an isolated service,
    // and install a disposable read-scoped credential directly in its store.
    let (service, _) = hosted(&state, "remote-http");
    let Transport::InProcess(host) = &*service.transport else {
        unreachable!("the hosted fixture starts in process");
    };
    let mut server_state = host.control_state();
    server_state.local_admin = false;
    let minted = thegn_svc::control::auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "isolated TUI fixture",
        None,
        None,
        0,
    );
    server_state
        .store
        .lock()
        .unwrap()
        .put_pairing(&minted.row)
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, thegn_svc::control::http::router(server_state))
            .await
            .unwrap();
    });

    // The production selector refuses missing credentials before it can pick
    // either local transport, and the remote handle reaches the service only
    // with the fixture-issued scoped token.
    let select = |token: Option<String>| {
        resolve_connect(
            &ConnectInputs {
                connect_flag: Some(origin.clone()),
                ..ConnectInputs::default()
            },
            move || token,
            |_| unreachable!("an origin is not a peer"),
        )
    };
    let Err(missing) = select(None) else {
        panic!("remote startup without a token must fail");
    };
    assert!(missing.to_string().contains("needs a token"), "{missing}");
    let invalid = open_for_tui_with_inputs(
        &cfg,
        waker.clone(),
        select(Some("invalid-fixture-token".into())).unwrap(),
    )
    .await
    .unwrap();
    assert!(invalid.sessions().await.is_err());

    let remote = open_for_tui_with_inputs(&cfg, waker, select(Some(minted.token)).unwrap())
        .await
        .unwrap();
    assert_eq!(remote.transport_kind(), TransportKind::Remote);
    assert!(remote.sessions().await.unwrap().is_empty());

    server.abort();
    service.shutdown().await;
}

/// The `THEGN_CONTROL_ADDR` alias and `--connect host:port` parse to the same
/// TCP selection, the TUI opens it as a remote handle, and the handshake
/// feature check passes against a current service (it advertises `views.v1`
/// and `sidebar.v1`) while the same check names the server version when the
/// features are absent.
#[tokio::test]
async fn a_tcp_selection_opens_a_remote_handle_and_passes_the_feature_check() {
    use thegn_core::store::ControlStore;

    let state = IsolatedState::new();
    let waker: Arc<dyn Waker> = Arc::new(NoWake);
    let (service, _) = hosted(&state, "remote-tcp");
    let Transport::InProcess(host) = &*service.transport else {
        unreachable!("the hosted fixture starts in process");
    };
    let mut server_state = host.control_state();
    server_state.local_admin = false;
    let minted = thegn_svc::control::auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read"),
        "isolated TCP selection fixture",
        None,
        None,
        0,
    );
    server_state
        .store
        .lock()
        .unwrap()
        .put_pairing(&minted.row)
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socket = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        axum::serve(listener, thegn_svc::control::http::router(server_state))
            .await
            .unwrap();
    });

    let via_alias = resolve_connect(
        &ConnectInputs {
            alias: crate::cmd::session::env_control_addr(&|key| match key {
                "THEGN_CONTROL_ADDR" => Some(socket.clone()),
                "THEGN_CONTROL_TOKEN" => Some(minted.token.clone()),
                _ => None,
            }),
            ..ConnectInputs::default()
        },
        || None,
        |_| unreachable!("the alias is not a peer"),
    )
    .unwrap();
    let via_flag = resolve_connect(
        &ConnectInputs {
            connect_flag: Some(socket.clone()),
            ..ConnectInputs::default()
        },
        || Some(minted.token.clone()),
        |_| unreachable!("host:port is not a peer"),
    )
    .unwrap();
    for (name, selection) in [("alias", via_alias), ("flag", via_flag)] {
        let Some(ControlAddr::Tcp { addr, .. }) = &selection else {
            panic!("{name}: expected a TCP selection");
        };
        assert_eq!(addr, &socket, "{name}");

        let mut cfg = thegn_core::config::Config::default();
        cfg.daemon.enabled = false;
        let handle = open_for_tui_with_inputs(&cfg, waker.clone(), selection)
            .await
            .unwrap();
        assert_eq!(handle.transport_kind(), TransportKind::Remote, "{name}");
        let required = [
            thegn_proto::view::FEATURE_VIEWS_V1,
            thegn_proto::view::FEATURE_SIDEBAR_V1,
        ];
        let skew = handle.skew(&required).await.unwrap();
        assert_eq!(
            crate::view_feed::feature_refusal(&skew, handle.transport_kind()),
            None,
            "{name}: a current service passes the handshake check ({skew:?})"
        );
        let old = skew_policy(&required, &[]);
        let refusal = crate::view_feed::feature_refusal(&old, handle.transport_kind())
            .expect("a remote service without the view features is refused");
        assert!(refusal.contains("sidebar.v1"), "{refusal}");
        assert!(
            refusal.contains(crate::control_handle::VIEW_FEATURE_SERVER_VERSION),
            "{refusal}"
        );
    }

    server.abort();
    service.shutdown().await;
}

/// THE-4605: with a remote server selected, choosing an agent opens the
/// server's agent. Both sides configure `worker`, each in its own home, and
/// the pane shows the server's one: nothing of the client's command crosses.
#[tokio::test(flavor = "multi_thread")]
async fn a_remote_agent_pane_runs_the_servers_agent_not_the_clients() {
    use crate::pane::PaneEvent;
    use thegn_core::store::{ControlStore, WorkspaceStore};

    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let state = IsolatedState::new();
    let side = |name: &str| {
        let home = state.root().join(format!("{name}-home"));
        std::fs::create_dir_all(&home).unwrap();
        let script = home.join("agent.sh");
        std::fs::write(&script, format!("echo ran-on-{name}\nsleep 30\n")).unwrap();
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.enabled = false;
        cfg.agents = vec![thegn_core::config::NamedCommand {
            name: "worker".into(),
            command: format!("sh {}", script.display()),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: None,
            drawer_cwd: None,
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
        }];
        (home, cfg)
    };
    let (server_home, server_cfg) = side("server");
    let (_client_home, client_cfg) = side("client");
    let worktree = server_home.join("wt");
    std::fs::create_dir_all(&worktree).unwrap();
    let worktree = worktree.to_string_lossy().into_owned();

    let mut seed = super::fixture::seed(&state, "remote-agent");
    seed.config = Arc::new(server_cfg);
    seed.db
        .lock()
        .unwrap()
        .put_worktree("app/wt", "/x/app", &worktree, "tg/wt", None, None)
        .unwrap();
    let service = ControlHandle::in_process(seed, Arc::new(NoWake));
    let Transport::InProcess(host) = &*service.transport else {
        unreachable!("the hosted fixture starts in process");
    };
    let mut server_state = host.control_state();
    server_state.local_admin = false;
    let minted = thegn_svc::control::auth::mint(
        TokenKind::Control,
        ScopeSet::parse("read,write,exec"),
        "isolated remote pane fixture",
        None,
        None,
        0,
    );
    server_state
        .store
        .lock()
        .unwrap()
        .put_pairing(&minted.row)
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        axum::serve(listener, thegn_svc::control::http::router(server_state))
            .await
            .unwrap();
    });

    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    let mut panes = crate::panes::Panes::new(tx);
    let mut daemon = client_cfg.daemon.clone();
    daemon.enabled = true;
    panes.set_daemon_config(daemon);
    panes.set_control_addr(Some(ControlAddr::Tcp {
        addr,
        token: minted.token,
    }));
    let apply = crate::handlers::launch::server_launch(
        &client_cfg,
        "app/wt".into(),
        &worktree,
        crate::handlers::launch::LaunchRequest::Choice("worker".into()),
        crate::perf_timing::PaneRequestId::next(),
    );
    let center = crate::compositor::Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 24,
    };
    panes
        .spawn_spec(&apply.specs[0], None, None, center)
        .expect("the agent pane opens");

    let mut seen = String::new();
    within("the server's agent output", async {
        while !seen.contains("ran-on-server") {
            match rx.recv().await {
                Some(PaneEvent::Output(_, bytes)) => {
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                }
                Some(PaneEvent::Exit(_, code)) => panic!("the pane exited ({code:?}): {seen}"),
                Some(_) => {}
                None => panic!("the pane channel closed: {seen}"),
            }
        }
    })
    .await;
    assert!(!seen.contains("ran-on-client"), "{seen}");
    let sessions = service.sessions().await.unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].worktree.as_deref(), Some(worktree.as_str()));

    drop(panes);
    server.abort();
    service.shutdown().await;
}

/// Wait for the service's durable exited roster row instead of the `wait`
/// endpoint. Session teardown publishes the tombstone and exit event before it
/// removes the live child entry; `wait` can observe that gap and answer
/// `NotFound` even though the child was successfully reaped.
async fn wait_for_exited_session(handle: &ControlHandle, session: &str, name: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let rows = handle
            .sessions()
            .await
            .unwrap_or_else(|error| panic!("{name} session roster failed: {error}"));
        if rows
            .iter()
            .any(|row| row.id == session && row.exited_at_ms.is_some())
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{name} child was not reaped before the deadline"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn an_unreachable_unix_socket_is_a_transport_failure_not_a_refusal() {
    let state = IsolatedState::new();
    let handle = ControlHandle::socket(
        ControlClient::new(ControlAddr::Unix(state.root().join("nobody-home.sock"))),
        Arc::new(NoWake),
    );
    let error = handle.sessions().await.unwrap_err();
    assert!(matches!(error, HandleError::Transport(_)), "{error}");
    assert_eq!(error.code(), None);
}

#[tokio::test]
async fn in_process_calls_are_authorised_per_verb_and_only_writes_are_audited() {
    // The authority is the local admin, which holds every scope, so every verb
    // passes; what this pins is that each one goes through the same check and
    // leaves the record a socket local-admin call leaves.
    let state = IsolatedState::new();
    let (handle, _wake) = hosted(&state, "scope");
    let Transport::InProcess(host) = &*handle.transport else {
        unreachable!();
    };
    let records: audit_capture::Records = Default::default();
    let _guard = tracing::subscriber::set_default(audit_capture::AuditOnly(records.clone()));

    host.authorize_verb(thegn_core::control::Verb::KillSession, "s9")
        .expect("the local admin may kill");
    host.authorize_verb(thegn_core::control::Verb::ListSessions, "")
        .expect("the local admin may read");

    let records = records.lock().unwrap().clone();
    assert_eq!(records.len(), 1, "a write is audited, a read is not");
    assert_eq!(records[0]["capability"], "sessions.kill");
    assert_eq!(records[0]["resource"], "s9");
    assert_eq!(records[0]["outcome"], "ok");
    assert_eq!(records[0]["pairing_id"], "local");
}

/// The parity script against the REAL daemon entrypoint, not the in-process
/// host's own listener. The test above proves the router equals the trait; this
/// proves the daemon as constructed by `daemon::run` (its registry row, its
/// producers, its own listener) says the same things to the same script.
///
/// `daemon::run` installs process-wide state (signal handlers, the diagnostics
/// ring, the cpu-cap limits), which is why this belongs to a one-process-per-test
/// runner: `cargo nextest run -p thegn-host real_daemon`. It runs the daemon on
/// its own thread and runtime, on a temp socket under the isolated state root,
/// and ends it with the daemon's own shutdown verb, joining the thread, so
/// nothing outlives the test. Audit records are not compared: the daemon's
/// handlers run on another thread, outside the test's thread-local subscriber.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_real_daemon_entrypoint_gives_the_same_transcript_as_the_in_process_host() {
    let state = IsolatedState::new();
    let (in_process, _wake) = hosted(&state, "against-real");
    let socket = state.root().join("real-daemon").join("d.sock");

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let daemon_socket = socket.clone();
    let daemon = thegn_core::thread_name::spawn_named("thegn-real-dmn", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        let cfg = thegn_core::config::Config::default();
        let result = crate::daemon::run_blocking(&cfg, Some(daemon_socket));
        if done_tx.send(result.map_err(|e| format!("{e:#}"))).is_err() {
            tracing::debug!(target: "thegn::control_handle", "the test ended before its daemon did");
        }
    });

    let client = ControlClient::new(ControlAddr::Unix(socket));
    within("the daemon to answer", async {
        loop {
            if client.health().await.is_ok() {
                return;
            }
            if let Ok(early) = done_rx.try_recv() {
                panic!("the daemon exited before it was reachable: {early:?}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    let real = ControlHandle::socket(client.clone(), Arc::new(NoWake));

    let direct = script(&in_process).await;
    let wire = script(&real).await;
    assert_eq!(
        direct, wire,
        "the real daemon and the in-process host observed different things:\n{direct:#?}"
    );

    client
        .call_raw("POST", "/v1/daemon/shutdown", None)
        .await
        .expect("the daemon accepts its own shutdown verb");
    let ended = tokio::task::spawn_blocking(move || done_rx.recv_timeout(STEP))
        .await
        .expect("join")
        .expect("the daemon ends after its shutdown verb");
    assert_eq!(ended, Ok(()), "a clean daemon shutdown");
    daemon.join().expect("the daemon thread joins");
    in_process.shutdown().await;
}

/// The scope refusals of `actions.invoke` are a property of the token, not of
/// the transport: the HTTP listener (`thegn-svc` `actions_invoke_...` tests)
/// and this in-process handle ask the same `authorize_invoke`, so a git-only
/// token, a write-only token and a read token are refused here exactly as they
/// are over HTTP (`no_scope`, naming the first scope they lack), and only a
/// token holding every required scope gets through to the service.
#[tokio::test]
async fn actions_invoke_scope_refusals_match_the_http_listener() {
    use thegn_core::control::Scope;
    let state = IsolatedState::new();
    // (grant, action, expected refusal naming the missing scope)
    let cases: &[(&[Scope], &str, Option<Scope>)] = &[
        (&[Scope::Git], "git-fetch", Some(Scope::Write)),
        (&[Scope::Write], "git-fetch", Some(Scope::Git)),
        (&[Scope::Read], "git-fetch", Some(Scope::Write)),
        (&[Scope::Git], "mark-all-read", Some(Scope::Write)),
        (&[Scope::Read], "mark-all-read", Some(Scope::Write)),
        (&[Scope::Write], "mark-all-read", None),
        (&[Scope::Write], "sandbox-profile", Some(Scope::Admin)),
    ];
    for (n, (grant, id, missing)) in cases.iter().enumerate() {
        let handle = hosted_with_scopes(&state, &format!("scoped{n}"), grant);
        let records: audit_capture::Records = Default::default();
        let _guard = tracing::subscriber::set_default(audit_capture::AuditOnly(records.clone()));
        let outcome = handle
            .invoke_action(ActionInvokeReq {
                id: (*id).into(),
                worktree: Some("/definitely/not/a/worktree".into()),
                session: None,
                path: None,
                args: serde_json::json!({}),
                remote_composed: false,
            })
            .await;
        match missing {
            Some(need) => {
                let HandleError::Api { code, message } = outcome.unwrap_err() else {
                    panic!("{id} as {grant:?}: expected a typed refusal");
                };
                assert_eq!(code, ControlErrorCode::NoScope, "{id} as {grant:?}");
                assert!(
                    message.contains(need.as_str()),
                    "{id} as {grant:?}: the refusal names {}: {message}",
                    need.as_str()
                );
                let seen = records.lock().unwrap().clone();
                assert_eq!(seen.len(), 1, "{id} as {grant:?}: one refusal record");
                assert_eq!(seen[0]["capability"], "actions.invoke");
                assert_eq!(seen[0]["resource"], *id);
                assert_eq!(seen[0]["outcome"], "no_scope");
            }
            None => {
                // Authorised: whatever the service then says, it is not a scope refusal.
                if let Err(HandleError::Api { code, .. }) = outcome {
                    assert_ne!(code, ControlErrorCode::NoScope, "{id} as {grant:?}");
                }
            }
        }
    }
}

/// A call that passes authorisation names the action and then the resource it
/// acts on, as the direct route would have: `git.sync` against the worktree.
#[tokio::test]
async fn an_authorised_action_is_audited_against_its_worktree() {
    use thegn_core::control::Scope;
    let state = IsolatedState::new();
    let handle = hosted_with_scopes(&state, "audited", &[Scope::Write, Scope::Git]);
    let records: audit_capture::Records = Default::default();
    let _guard = tracing::subscriber::set_default(audit_capture::AuditOnly(records.clone()));
    // The service refuses an unregistered worktree after authorisation; the
    // audit trail is what this test is about.
    drop(
        handle
            .invoke_action(ActionInvokeReq {
                id: "git-fetch".into(),
                worktree: Some("/definitely/not/a/worktree".into()),
                session: None,
                path: None,
                args: serde_json::json!({}),
                remote_composed: false,
            })
            .await,
    );
    let seen = records.lock().unwrap().clone();
    let pairs: Vec<(String, String)> = seen
        .iter()
        .map(|r| (r["capability"].clone(), r["resource"].clone()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("actions.invoke".to_owned(), "git-fetch".to_owned()),
            (
                "git.sync".to_owned(),
                "/definitely/not/a/worktree".to_owned()
            ),
        ]
    );
}
