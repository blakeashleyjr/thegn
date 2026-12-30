//! Which programs a new session names, by the kind of connection.

use super::*;
use crate::net::{ConnState, ToolKind};
use crate::net_native::NetKind;
use crate::shell::{Options, RemoteTarget};

const WORKTREE: &str = "/home/demo/code/thegn/merry-stream";
const EDITOR: OpenKind = OpenKind::Tool(ToolKind::Editor);
const NO_EXEC: &str = "missing required scope: exec";

/// The driver `thegn-gui <argv>` starts, through the mapping `main` and the
/// shell use.
fn started_with(argv: &[&str]) -> NetKind {
    let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
    let args = crate::cli::parse(&argv).unwrap();
    let remote = RemoteTarget::from_args(&args, false, Some("t")).unwrap();
    // `main` checks that the path exists; nothing listens here.
    let socket = args
        .forwarded_socket
        .clone()
        .or_else(|| args.socket.clone());
    Options::connecting(&args, remote, socket).net_kind()
}

/// Loopback on purpose: an SSH forward looks like this.
fn connected_by_url() -> NetKind {
    started_with(&["--connect", "http://127.0.0.1:8484"])
}

fn forwarded_socket() -> NetKind {
    started_with(&["--forwarded-socket", "/run/thegn/daemon.sock"])
}

fn local_socket() -> NetKind {
    started_with(&["--socket", "/run/thegn/daemon.sock"])
}

fn start(d: &Daemon, programs: live::Programs) -> (Harness, tokio::task::JoinHandle<()>) {
    let (h, crx, sink) = harness();
    let client = Client::new(Arc::new(Scripted(d.clone())));
    let driver = tokio::task::spawn_local(live::run(client, crx, sink, programs));
    (h, driver)
}

async fn greeted(h: &Harness) {
    h.until("the greeting", |t| {
        t.iter().any(|e| matches!(e, NetEvent::Hello { .. }))
    })
    .await;
}

fn open(h: &Harness, pane: u32, kind: OpenKind) {
    h.send(NetCmd::Open {
        pane,
        term: PaneTerm::new(24, 80),
        worktree: Some(WORKTREE.into()),
        rows: 24,
        cols: 80,
        kind,
    });
}

async fn opened(h: &Harness, pane: u32) {
    h.until("the session", |t| {
        t.iter()
            .any(|e| matches!(e, NetEvent::PaneSession { pane: p, .. } if *p == pane))
    })
    .await;
}

fn open_editor_drawer(h: &Harness) {
    h.send(NetCmd::OpenDrawer {
        token: 7,
        worktree: WORKTREE.into(),
        rows: 24,
        cols: 80,
        tool: ToolKind::Editor,
    });
}

async fn drawer_opened(h: &Harness) {
    h.until("the drawer", |t| {
        t.iter()
            .any(|e| matches!(e, NetEvent::DrawerOpened { result: Ok(_), .. }))
    })
    .await;
}

/// With `SHELL` and `EDITOR` set to `/nonexistent` in the client, open a shell,
/// an editor tab and an editor drawer the way `kind` does.
fn open_everything(kind: &NetKind, d: &Daemon) {
    let programs =
        kind.programs(|name| matches!(name, "SHELL" | "EDITOR").then(|| "/nonexistent".into()));
    run_local(async {
        let (h, driver) = start(d, programs);
        greeted(&h).await;
        for (pane, kind) in [(1, OpenKind::Shell), (2, EDITOR)] {
            open(&h, pane, kind);
            opened(&h, pane).await;
        }
        open_editor_drawer(&h);
        drawer_opened(&h).await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

/// Open `kind` on a daemon that is elsewhere, wait for the pane's error, and
/// return what the app was told.
fn open_and_fail(d: &Daemon, kind: OpenKind) -> Vec<NetEvent> {
    let mut trace = Vec::new();
    run_local(async {
        let (h, driver) = start(d, live::Programs::remote());
        greeted(&h).await;
        open(&h, 1, kind);
        h.until("the failure", |t| {
            t.iter().any(|e| {
                matches!(
                    e,
                    NetEvent::PaneStatus {
                        pane: 1,
                        status: PaneStatus::Error(_)
                    }
                )
            })
        })
        .await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
        trace = h.trace.borrow().clone();
    });
    trace
}

fn daemon(launch: bool) -> Daemon {
    let d = scripted(Daemons::Stream);
    d.0.lock().unwrap().launch = launch;
    d
}

fn argvs(d: &Daemon) -> Vec<Vec<String>> {
    d.0.lock().unwrap().open_argvs.clone()
}

/// How many `launch.open` requests were sent, answered or not.
fn launches(d: &Daemon) -> usize {
    d.0.lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(method, route, _)| method == "POST" && route == "/v1/launch/open")
        .count()
}

fn refusal(status: u16, code: &str, error: &str) -> Reply {
    Reply::Status(status, serde_json::json!({ "error": error, "code": code }))
}

/// Answer the next launch with `reply`.
fn next_launch(d: &Daemon, reply: Reply) {
    d.0.lock().unwrap().faults.push(Fault {
        method: "POST",
        route: "/v1/launch/open",
        reply,
    });
}

#[test]
fn a_daemon_elsewhere_chooses_its_own_programs_and_never_sees_this_machines_programs() {
    for kind in [connected_by_url(), forwarded_socket()] {
        let d = daemon(true);
        open_everything(&kind, &d);
        let st = d.0.lock().unwrap();
        let asked: Vec<_> = st
            .launch_requests
            .iter()
            .map(|r| (r.id.as_str(), r.worktree.as_str()))
            .collect();
        assert_eq!(
            asked,
            [
                ("shell", WORKTREE),
                ("tool:editor", WORKTREE),
                ("tool:editor", WORKTREE)
            ],
            "{kind:?}: a shell, an editor tab and an editor drawer"
        );
        assert!(st.launch_requests.iter().all(|r| r.env.is_empty()));
        assert!(st.open_argvs.is_empty(), "{kind:?}: no argv was sent");
    }
}

#[test]
fn a_server_without_an_editor_tool_runs_vi() {
    let d = daemon(true);
    let missing = "not found: unknown launch catalog id `tool:editor`";
    next_launch(&d, refusal(404, "not_found", missing));
    run_local(async {
        let (h, driver) = start(&d, live::Programs::remote());
        greeted(&h).await;
        open_editor_drawer(&h);
        drawer_opened(&h).await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    assert_eq!(argvs(&d), [["vi"]]);
}

#[test]
fn a_daemon_elsewhere_without_a_launch_route_runs_sh() {
    for kind in [connected_by_url(), forwarded_socket()] {
        let d = daemon(false);
        open_everything(&kind, &d);
        assert!(d.0.lock().unwrap().launch_requests.is_empty());
        assert_eq!(argvs(&d), [["/bin/sh"], ["vi"], ["vi"]], "{kind:?}");
    }
}

#[test]
fn a_token_without_the_exec_scope_still_opens_programs_by_name() {
    let d = daemon(true);
    for _ in 0..3 {
        next_launch(&d, refusal(403, "no_scope", NO_EXEC));
    }
    open_everything(&connected_by_url(), &d);
    assert_eq!(argvs(&d), [["/bin/sh"], ["vi"], ["vi"]]);
}

/// Falling back would step around a policy, a sandbox the daemon refused to
/// start or a worktree it does not know, or start a second session after a lost
/// reply.
#[test]
fn any_other_launch_failure_is_reported_and_opens_nothing() {
    for kind in [OpenKind::Shell, EDITOR] {
        for (why, reply) in [
            (
                "no sandbox",
                refusal(
                    412,
                    "failed_precondition",
                    "failed precondition: no sandbox",
                ),
            ),
            (
                "device policy",
                refusal(
                    403,
                    "no_scope",
                    "device-policy: launch.open is not allowed for this device",
                ),
            ),
            (
                "Lead confinement",
                refusal(403, "no_scope", "lead-confined: launch.open: not allowed"),
            ),
            (
                "a gateway",
                Reply::Status(403, serde_json::json!({ "error": NO_EXEC })),
            ),
            (
                "unregistered worktree",
                refusal(
                    404,
                    "not_found",
                    &format!("not found: worktree not registered with thegn: {WORKTREE}"),
                ),
            ),
            ("lost reply", Reply::Broken),
        ] {
            let d = daemon(true);
            next_launch(&d, reply);
            open_and_fail(&d, kind);
            assert_eq!(launches(&d), 1, "{kind:?}, {why}");
            assert!(argvs(&d).is_empty(), "{kind:?}, {why}: no second open");
        }
    }
}

/// The first launch may have started a session; a refusal of its replay does not
/// say otherwise, even one that would allow the fallback by itself.
#[test]
fn a_refused_replay_of_a_lost_launch_is_an_unknown_outcome_and_opens_nothing() {
    for kind in [OpenKind::Shell, EDITOR] {
        let d = daemon(true);
        d.0.lock().unwrap().idempotency = true;
        next_launch(&d, Reply::Broken);
        next_launch(&d, refusal(403, "no_scope", NO_EXEC));
        let trace = open_and_fail(&d, kind);
        assert_eq!(launches(&d), 2, "{kind:?}: one replay with the same key");
        assert!(argvs(&d).is_empty(), "{kind:?}: no sessions.open followed");
        assert!(
            trace
                .iter()
                .any(|e| matches!(e, NetEvent::OutcomeUnknown { .. })),
            "{kind:?}: {trace:#?}"
        );
    }
}

/// Commands are taken before the greeting: an open then must not assume the
/// daemon has no `launch.v1`, or it steps around the worktree's sandbox.
#[test]
fn an_open_before_the_greeting_waits_for_what_the_daemon_supports() {
    for launch in [true, false] {
        let d = daemon(launch);
        d.0.lock().unwrap().feed_delay = Duration::from_millis(200);
        run_local(async {
            let (h, driver) = start(&d, live::Programs::remote());
            open(&h, 1, OpenKind::Shell);
            open_editor_drawer(&h);
            opened(&h, 1).await;
            drawer_opened(&h).await;
            h.send(NetCmd::Shutdown);
            driver.await.unwrap();
        });
        let mut argvs = argvs(&d);
        argvs.sort();
        if launch {
            assert_eq!(launches(&d), 2);
            assert!(argvs.is_empty(), "{argvs:?}");
        } else {
            assert_eq!(launches(&d), 0);
            assert_eq!(argvs, [["/bin/sh"], ["vi"]]);
        }
    }
}

/// The daemon that comes back may be a newer one.
#[test]
fn an_open_while_the_feed_is_down_waits_for_the_next_greeting() {
    let d = daemon(false);
    run_local(async {
        let (h, driver) = start(&d, live::Programs::remote());
        greeted(&h).await;
        {
            let mut st = d.0.lock().unwrap();
            st.launch = true;
            st.feed_delay = Duration::from_millis(200);
            st.feed_tx
                .as_ref()
                .expect("an event feed")
                .unbounded_send(WsIncoming::Closed {
                    clean: false,
                    reason: "restart".into(),
                })
                .unwrap();
        }
        h.until("the drop", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::Conn(ConnState::Reconnecting(_))))
        })
        .await;
        open(&h, 1, OpenKind::Shell);
        opened(&h, 1).await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    assert_eq!(launches(&d), 1);
    assert!(argvs(&d).is_empty());
}

#[test]
fn a_daemon_on_this_machine_runs_this_machines_programs() {
    let d = daemon(true);
    open_everything(&local_socket(), &d);
    assert!(d.0.lock().unwrap().launch_requests.is_empty());
    assert_eq!(argvs(&d), [["/nonexistent"]; 3]);
}
