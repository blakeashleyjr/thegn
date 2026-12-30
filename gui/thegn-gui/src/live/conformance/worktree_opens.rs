//! THE-4730: what a worktree's shell and tool panes ask the daemon for. A raw
//! argv runs on the host outside the worktree's sandbox, and no reply says what
//! a worktree's effective isolation is, so neither ever sends one.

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
    configure_tools(&d, &["lazygit"]);
    pin(&d, "sealed");
    let session = open(&d, OpenKind::Tool(ToolKind::Lazygit), Some(WORKTREE)).unwrap();
    assert_eq!(session, "live-1");
    assert_eq!(launched_ids(&d), ["tool:lazygit"]);
    assert!(raw_argvs(&d).is_empty());
}

#[test]
fn a_tool_with_no_catalog_id_is_refused_whatever_the_pin_says() {
    // No pin (`profile: null`) means "inherits", which may be sealed, and a
    // zone floor can raise a `standard` pin to sealed.
    for profile in [Some("sealed"), Some("standard"), None] {
        let d = scripted(Daemons::Stream);
        if let Some(profile) = profile {
            pin(&d, profile);
        }
        let why = open(&d, OpenKind::Tool(ToolKind::Lazygit), Some(WORKTREE)).unwrap_err();
        assert!(why.contains("lazygit refused"), "{profile:?}: {why}");
        assert!(
            why.contains("Add a [[tools]] entry named \"lazygit\""),
            "{profile:?}: {why}"
        );
        assert!(raw_argvs(&d).is_empty(), "{profile:?}");
        assert_eq!(d.0.lock().unwrap().opened, 0, "{profile:?}");
    }
}

#[test]
fn a_tool_with_no_worktree_still_runs_by_name() {
    let d = scripted(Daemons::Stream);
    open(&d, OpenKind::Tool(ToolKind::Lazygit), None).unwrap();
    assert!(launched_ids(&d).is_empty());
    assert_eq!(raw_argvs(&d), [["lazygit"]]);
}

/// Run `action` in an app showing the worktree, wired to `d` through the real
/// driver, in a window of this width; the app once everything has settled.
fn act_in_app(d: &Daemon, width: u32, action: UiAction) -> App {
    let mut out = None;
    let d = d.clone();
    run_local(async {
        let (h, crx, sink) = harness();
        let client = Client::new(Arc::new(Scripted(d)));
        let driver = tokio::task::spawn_local(live::run(client, crx, sink, vec!["/bin/sh".into()]));
        let mut app = drawer_scene(&h).await;
        let mut fx = app.update(UiEvent::Resized { width, height: 900 });
        fx.extend(app.update(UiEvent::Action(action)));
        flush(&mut app, &h, fx).await;
        out = Some(app);
        h.send(NetCmd::Shutdown);
        driver.await.unwrap();
    });
    out.unwrap()
}

fn toasted(app: &App, text: &str) -> bool {
    let toasts = app.surfaces.toasts.items();
    toasts.iter().any(|t| t.text.contains(text))
}

#[test]
fn the_yazi_action_opens_a_configured_tool_in_a_sealed_worktree() {
    let d = scripted(Daemons::Stream);
    configure_tools(&d, &["yazi"]);
    pin(&d, "sealed");
    let app = act_in_app(&d, 1600, UiAction::OpenYazi);
    let slot = drawer_slot(&app);
    assert!(slot.open);
    assert_eq!(slot.session.as_deref(), Some("live-1"));
    assert_eq!(launched_ids(&d), ["tool:yazi"]);
    assert!(raw_argvs(&d).is_empty());

    // With no entry it is refused, says what to configure, and runs nothing.
    let d = scripted(Daemons::Stream);
    pin(&d, "sealed");
    let app = act_in_app(&d, 1600, UiAction::OpenYazi);
    assert_eq!(drawer_slot(&app).session, None);
    assert!(toasted(&app, "Add a [[tools]] entry named \"yazi\""));
    assert!(raw_argvs(&d).is_empty());
}

#[test]
fn a_write_only_split_too_narrow_for_status_text_still_says_why_it_is_blank() {
    let d = scripted(Daemons::Stream);
    refuse_launch(&d, 403, "no_scope");
    let app = act_in_app(&d, 420, UiAction::SplitRight);
    let pane = app.tabs[app.active].focus;
    let layout = app.layout();
    let geom = layout.panes.iter().find(|g| g.id == pane).unwrap();
    assert_ne!(
        geom.shed,
        crate::layout::HeaderShed::Full,
        "premise: this header has no room for the status"
    );
    assert!(matches!(app.panes[&pane].status, PaneStatus::Error(_)));
    assert_eq!(app.panes[&pane].session, None);
    assert!(toasted(&app, "needs the exec scope"));
    assert!(raw_argvs(&d).is_empty());
    assert_eq!(d.0.lock().unwrap().opened, 0);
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
    configure_tools(&d, &["lazygit"]);
    assert_eq!(run(&d).unwrap(), "live-1");
    assert!(raw_argvs(&d).is_empty());

    let d = scripted(Daemons::Stream);
    refuse_launch(&d, 403, "no_scope");
    let why = run(&d).unwrap_err();
    assert!(why.contains("needs the exec scope"), "{why}");
    assert!(raw_argvs(&d).is_empty());
}
