//! Which programs a new session names, by the kind of connection.

use super::*;
use crate::net::{ConnState, ToolKind};
use crate::net_native::NetKind;

const WORKTREE: &str = "/home/demo/code/thegn/merry-stream";

fn connected_by_url() -> NetKind {
    NetKind::Remote {
        // Loopback on purpose: an SSH forward looks like this.
        origin: "http://127.0.0.1:8484".into(),
        token: "t".into(),
        allow_plaintext_remote: false,
    }
}

fn socket(forwarded: bool) -> NetKind {
    NetKind::Live {
        socket: "/run/thegn/daemon.sock".into(),
        forwarded,
    }
}

/// With `SHELL` and `EDITOR` set to `/nonexistent` in the client, open a shell,
/// an editor tab and an editor drawer the way `kind` does.
fn open_everything(kind: &NetKind, d: &Daemon) {
    let programs =
        kind.programs(|name| matches!(name, "SHELL" | "EDITOR").then(|| "/nonexistent".into()));
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver = tokio::task::spawn_local(live::run(client, crx, sink, programs));
        h.until("connection", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::Conn(ConnState::Connected)))
        })
        .await;
        // The greeting's features are recorded in the same turn it is reported.
        h.until("the greeting", |t| {
            t.iter().any(|e| matches!(e, NetEvent::Hello { .. }))
        })
        .await;
        for (pane, kind) in [(1, OpenKind::Shell), (2, OpenKind::Tool(ToolKind::Editor))] {
            h.send(NetCmd::Open {
                pane,
                term: PaneTerm::new(24, 80),
                worktree: Some(WORKTREE.into()),
                rows: 24,
                cols: 80,
                kind,
            });
            h.until("the session", |t| {
                t.iter()
                    .any(|e| matches!(e, NetEvent::PaneSession { pane: p, .. } if *p == pane))
            })
            .await;
        }
        h.send(NetCmd::OpenDrawer {
            token: 7,
            worktree: WORKTREE.into(),
            rows: 24,
            cols: 80,
            tool: ToolKind::Editor,
        });
        h.until("the drawer", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::DrawerOpened { result: Ok(_), .. }))
        })
        .await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
}

fn daemon(launch: bool) -> Daemon {
    let d = scripted(Daemons::Stream);
    d.0.lock().unwrap().launch = launch;
    d
}

fn argvs(d: &Daemon) -> Vec<Vec<String>> {
    d.0.lock().unwrap().open_argvs.clone()
}

#[test]
fn a_daemon_elsewhere_chooses_its_own_programs_and_never_sees_this_machines_programs() {
    for kind in [connected_by_url(), socket(true)] {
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

/// Refuse the next `n` launches with `status`.
fn refuse_launches(d: &Daemon, n: usize, status: u16, code: &str) {
    let mut st = d.0.lock().unwrap();
    for _ in 0..n {
        st.faults.push(Fault {
            method: "POST",
            route: "/v1/launch/open",
            reply: Reply::Status(status, serde_json::json!({ "error": code, "code": code })),
        });
    }
}

#[test]
fn a_server_without_an_editor_tool_runs_vi() {
    let d = daemon(true);
    let programs = live::Programs::remote();
    refuse_launches(&d, 1, 404, "not_found");
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d.clone())));
        let driver = tokio::task::spawn_local(live::run(client, crx, sink, programs));
        h.until("the greeting", |t| {
            t.iter().any(|e| matches!(e, NetEvent::Hello { .. }))
        })
        .await;
        h.send(NetCmd::OpenDrawer {
            token: 7,
            worktree: WORKTREE.into(),
            rows: 24,
            cols: 80,
            tool: ToolKind::Editor,
        });
        h.until("the drawer", |t| {
            t.iter()
                .any(|e| matches!(e, NetEvent::DrawerOpened { result: Ok(_), .. }))
        })
        .await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    assert_eq!(argvs(&d), [["vi"]]);
}

#[test]
fn a_daemon_elsewhere_without_a_launch_route_runs_sh() {
    for kind in [connected_by_url(), socket(true)] {
        let d = daemon(false);
        open_everything(&kind, &d);
        assert!(d.0.lock().unwrap().launch_requests.is_empty());
        assert_eq!(argvs(&d), [["/bin/sh"], ["vi"], ["vi"]], "{kind:?}");
    }
}

#[test]
fn a_token_without_the_exec_scope_still_opens_programs_by_name() {
    let d = daemon(true);
    refuse_launches(&d, 3, 403, "forbidden");
    open_everything(&connected_by_url(), &d);
    assert_eq!(argvs(&d), [["/bin/sh"], ["vi"], ["vi"]]);
}

/// Falling back would run the shell outside the sandbox the daemon refused to
/// start, or start a second one after a lost reply.
#[test]
fn any_other_launch_failure_is_reported_and_opens_nothing() {
    for reply in [
        Reply::Status(
            412,
            serde_json::json!({ "error": "no sandbox", "code": "failed_precondition" }),
        ),
        Reply::Broken,
    ] {
        let d = daemon(true);
        d.0.lock().unwrap().faults.push(Fault {
            method: "POST",
            route: "/v1/launch/open",
            reply,
        });
        run_local(async {
            let (h, crx, sink) = harness();
            let client = Client::new(Arc::new(Scripted(d.clone())));
            let programs = live::Programs::remote();
            let driver = tokio::task::spawn_local(live::run(client, crx, sink, programs));
            h.until("the greeting", |t| {
                t.iter().any(|e| matches!(e, NetEvent::Hello { .. }))
            })
            .await;
            h.send(NetCmd::Open {
                pane: 1,
                term: PaneTerm::new(24, 80),
                worktree: Some(WORKTREE.into()),
                rows: 24,
                cols: 80,
                kind: OpenKind::Shell,
            });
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
        });
        assert!(argvs(&d).is_empty(), "no second open");
    }
}

#[test]
fn a_daemon_on_this_machine_runs_this_machines_programs() {
    let d = daemon(true);
    open_everything(&socket(false), &d);
    assert!(d.0.lock().unwrap().launch_requests.is_empty());
    assert_eq!(argvs(&d), [["/nonexistent"]; 3]);
}
