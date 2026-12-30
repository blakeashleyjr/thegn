//! THE-4730: what a worktree's shell and tool panes ask the daemon for. A raw
//! argv runs on the host outside the worktree's sandbox, so a shell never sends
//! one, and a tool only when the daemon has no entry for it and the worktree is
//! known not to be sealed.

use super::*;

const LAUNCH: &str = "/v1/launch/open";
const WORKTREE: &str = "/home/demo/code/thegn/merry-stream";

/// Open `kind` in `worktree` and return the opened session's id, or the pane's
/// error.
fn open(d: &Daemon, kind: OpenKind, worktree: Option<&str>) -> Result<String, String> {
    let mut out = None;
    let d = d.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver = tokio::task::spawn_local(live::run(client, crx, sink, vec!["/bin/sh".into()]));
        h.send(NetCmd::Open {
            pane: 1,
            term: PaneTerm::new(24, 80),
            worktree: worktree.map(Into::into),
            rows: 24,
            cols: 80,
            kind,
        });
        let answer = |t: &[NetEvent]| {
            t.iter().find_map(|e| match e {
                NetEvent::PaneSession { pane: 1, session } => Some(Ok(session.clone())),
                NetEvent::PaneStatus {
                    pane: 1,
                    status: PaneStatus::Error(why),
                } => Some(Err(why.clone())),
                _ => None,
            })
        };
        h.until("the open is answered", |t| answer(t).is_some())
            .await;
        out = answer(&h.trace.borrow());
        // Time for a (wrong) second open to show itself.
        h.settle().await;
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    out.unwrap()
}

fn launched_ids(d: &Daemon) -> Vec<String> {
    let st = d.0.lock().unwrap();
    st.launch_requests.iter().map(|r| r.id.clone()).collect()
}

fn raw_argvs(d: &Daemon) -> Vec<Vec<String>> {
    let st = d.0.lock().unwrap();
    st.raw_opens.iter().map(|s| s.argv.clone()).collect()
}

fn configure_lazygit(d: &Daemon) {
    d.0.lock().unwrap().catalog_tools.insert("lazygit".into());
}

fn pin(d: &Daemon, profile: &str) {
    d.0.lock().unwrap().sandbox_profile = Some(profile.into());
}

fn refuse_launch(d: &Daemon, status: u16, code: &str) {
    d.0.lock().unwrap().faults.push(Fault {
        method: "POST",
        route: LAUNCH,
        reply: Reply::Status(
            status,
            serde_json::json!({"error": "refused", "code": code}),
        ),
    });
}

#[test]
fn a_worktree_shell_is_a_launch_by_id_and_never_a_raw_argv() {
    let d = scripted(Daemons::Stream);
    pin(&d, "sealed");
    assert_eq!(open(&d, OpenKind::Shell, Some(WORKTREE)).unwrap(), "live-1");
    assert_eq!(launched_ids(&d), ["shell"]);
    assert_eq!(d.0.lock().unwrap().launch_requests[0].worktree, WORKTREE);
    assert!(raw_argvs(&d).is_empty());

    // Whatever the refusal, "no such entry" included, there is no fallback.
    for (status, code) in [(404, "not_found"), (412, "failed_precondition")] {
        let d = scripted(Daemons::Stream);
        refuse_launch(&d, status, code);
        assert!(open(&d, OpenKind::Shell, Some(WORKTREE)).is_err(), "{code}");
        assert!(raw_argvs(&d).is_empty(), "{code}");
    }
}

#[test]
fn a_shell_with_no_worktree_still_runs_the_clients_shell() {
    let d = scripted(Daemons::Stream);
    open(&d, OpenKind::Shell, None).unwrap();
    assert!(launched_ids(&d).is_empty());
    assert_eq!(raw_argvs(&d), [["/bin/sh"]]);
}

#[test]
fn a_configured_tool_opens_by_its_catalog_id_even_in_a_sealed_worktree() {
    let d = scripted(Daemons::Stream);
    configure_lazygit(&d);
    pin(&d, "sealed");
    let session = open(&d, OpenKind::Tool(ToolKind::Lazygit), Some(WORKTREE)).unwrap();
    assert_eq!(session, "reply-only-lazygit");
    assert_eq!(launched_ids(&d), ["tool:lazygit"]);
    assert!(raw_argvs(&d).is_empty());
}

#[test]
fn a_tool_with_no_catalog_id_is_refused_in_a_sealed_worktree() {
    let d = scripted(Daemons::Stream);
    pin(&d, "sealed");
    let why = open(&d, OpenKind::Tool(ToolKind::Lazygit), Some(WORKTREE)).unwrap_err();
    assert!(
        why.contains("lazygit runs on the host; not available in a sealed worktree"),
        "{why}"
    );
    assert!(raw_argvs(&d).is_empty());

    // A profile nobody could read may be sealed.
    let d = scripted(Daemons::Stream);
    d.0.lock().unwrap().faults.push(Fault {
        method: "GET",
        route: "/v1/worktrees/sandbox-profile",
        reply: Reply::Status(500, serde_json::json!({"error": "db", "code": "internal"})),
    });
    let why = open(&d, OpenKind::Tool(ToolKind::Lazygit), Some(WORKTREE)).unwrap_err();
    assert!(why.contains("could not read"), "{why}");
    assert!(raw_argvs(&d).is_empty());
}

#[test]
fn a_tool_with_no_catalog_id_runs_on_the_host_in_a_worktree_that_is_not_sealed() {
    let d = scripted(Daemons::Stream);
    pin(&d, "standard");
    open(&d, OpenKind::Tool(ToolKind::Lazygit), Some(WORKTREE)).unwrap();
    assert_eq!(raw_argvs(&d), [["lazygit"]]);
}

#[test]
fn a_write_only_token_gets_a_clear_refusal_and_opens_nothing() {
    for kind in [OpenKind::Shell, OpenKind::Tool(ToolKind::Lazygit)] {
        let d = scripted(Daemons::Stream);
        refuse_launch(&d, 403, "no_scope");
        let why = open(&d, kind, Some(WORKTREE)).unwrap_err();
        assert!(why.contains("needs the exec scope"), "{kind:?}: {why}");
        assert!(raw_argvs(&d).is_empty(), "{kind:?}");
        assert_eq!(d.0.lock().unwrap().opened, 0, "{kind:?}");
    }
}

#[test]
fn a_drawer_opens_by_catalog_id_and_a_write_only_token_is_refused_there_too() {
    let run = |d: &Daemon| {
        let mut out = None;
        let d = d.clone();
        run_local(async {
            let (h, crx, sink) = harness();
            let client = Client::new(Arc::new(Scripted(d)));
            let driver =
                tokio::task::spawn_local(live::run(client, crx, sink, vec!["/bin/sh".into()]));
            h.send(NetCmd::OpenDrawer {
                token: 7,
                worktree: WORKTREE.into(),
                rows: 20,
                cols: 80,
                tool: ToolKind::Lazygit,
            });
            let answer = |t: &[NetEvent]| {
                t.iter().find_map(|e| match e {
                    NetEvent::DrawerOpened { token: 7, result } => Some(result.clone()),
                    _ => None,
                })
            };
            h.until("the drawer is answered", |t| answer(t).is_some())
                .await;
            out = answer(&h.trace.borrow());
            h.send(NetCmd::Shutdown);
            driver.await.unwrap();
        });
        out.unwrap()
    };
    let d = scripted(Daemons::Stream);
    configure_lazygit(&d);
    assert_eq!(run(&d).unwrap(), "reply-only-lazygit");
    assert!(raw_argvs(&d).is_empty());

    let d = scripted(Daemons::Stream);
    refuse_launch(&d, 403, "no_scope");
    let why = run(&d).unwrap_err();
    assert!(why.contains("needs the exec scope"), "{why}");
    assert!(raw_argvs(&d).is_empty());
}
