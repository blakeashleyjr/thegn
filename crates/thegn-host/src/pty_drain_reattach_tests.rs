//! An initial attach that cannot reach its session must not forget it.

use super::*;
use crate::pane::PaneEvent;
use crate::session::{GroupKind, ProviderSession, Session, WorktreeGroup};
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use thegn_svc::provider::{ExecControl, ExecFrame, ExecSession, ExecSpec};

const LEAF: u32 = 7;
const SIBLING: u32 = 8;

type LiveEnds = (
    tokio::sync::mpsc::Sender<ExecFrame>,
    tokio::sync::mpsc::Receiver<ExecControl>,
);

/// A session host that refuses every attach until `reachable` is set. Every
/// `open` fails without saying whether it started a shell.
#[derive(Default)]
struct FlakySource {
    reachable: AtomicBool,
    /// Report the session as authoritatively absent.
    absent: AtomicBool,
    /// What an attach replays; `replayed` when unset.
    replay: Mutex<Option<Vec<u8>>>,
    opens: AtomicU32,
    attached: Mutex<Vec<String>>,
    health: Mutex<Vec<bool>>,
    live: Mutex<Vec<LiveEnds>>,
}

impl crate::pane_source::ExecSource for FlakySource {
    fn open<'a>(&'a self, _: &'a ExecSpec) -> BoxFuture<'a, anyhow::Result<ExecSession>> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(anyhow::anyhow!("must not open")) })
    }

    fn attach<'a>(
        &'a self,
        session: &'a str,
        _cols: u16,
        _rows: u16,
    ) -> BoxFuture<'a, anyhow::Result<ExecSession>> {
        Box::pin(async move {
            if !self.reachable.load(Ordering::SeqCst) {
                anyhow::bail!("transport unavailable");
            }
            self.attached.lock().unwrap().push(session.to_string());
            let (frames_tx, frames) = tokio::sync::mpsc::channel(8);
            let (control, control_rx) = tokio::sync::mpsc::channel(8);
            let (_, session_id) = tokio::sync::watch::channel(Some(session.to_string()));
            let replay = self.replay.lock().unwrap().clone();
            frames_tx
                .try_send(ExecFrame::Stdout(
                    replay.unwrap_or_else(|| b"replayed".to_vec()),
                ))
                .unwrap();
            self.live.lock().unwrap().push((frames_tx, control_rx));
            Ok(ExecSession {
                frames,
                control,
                session_id,
            })
        })
    }

    fn session_absent<'a>(&'a self, _: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
        Box::pin(async move { Ok(self.absent.load(Ordering::SeqCst)) })
    }

    fn report_health(&self, ok: bool) {
        self.health.lock().unwrap().push(ok);
    }
}

struct Harness {
    session: Session,
    pool: crate::workspace_pool::WorkspacePool,
    panes: Panes,
    rx: tokio::sync::mpsc::Receiver<PaneEvent>,
    source: Arc<FlakySource>,
    model: FrameModel,
    materialize_failed: HashSet<(String, usize)>,
    crashes: HashMap<(usize, usize), u32>,
    worktree: tempfile::TempDir,
    _state: crate::testenv::IsolatedState,
}

impl Harness {
    /// One restored tab whose leaf `LEAF` records the daemon session `warm-1`.
    fn new(kind: GroupKind) -> Self {
        let state = crate::testenv::IsolatedState::new();
        let worktree = tempfile::tempdir().unwrap();
        let path = match kind {
            GroupKind::Terminal => "",
            _ => worktree.path().to_str().unwrap(),
        };
        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![WorktreeGroup::new("app/wt", kind, path)],
            active: 0,
        };
        let tab = &mut session.worktrees[0].tabs[0];
        tab.center = crate::center::CenterTree::Leaf(LEAF);
        tab.focused_pane = LEAF;
        tab.pane_sessions.insert(
            LEAF,
            ProviderSession {
                provider: "daemon".into(),
                id: "local".into(),
                session: "warm-1".into(),
            },
        );
        tab.pane_cmds.insert(
            LEAF,
            crate::session::PaneCmd {
                argv: vec!["nvim".into()],
                cwd: None,
            },
        );
        tab.pane_scrollback.insert(LEAF, "saved history".into());

        let source = Arc::new(FlakySource::default());
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut panes = Panes::new(tx);
        let mut daemon_cfg = thegn_core::config::Config::default().daemon;
        daemon_cfg.enabled = true;
        panes.set_daemon_config(daemon_cfg);
        let effect_source = source.clone();
        panes.set_test_daemon_spawn(move |panes, session| {
            let session = session.ok_or_else(|| anyhow::anyhow!("record lost: fresh open"))?;
            Ok(panes.insert_test_attach_pane(effect_source.clone(), session.to_string()))
        });
        Self {
            session,
            pool: Default::default(),
            panes,
            rx,
            source,
            model: FrameModel::default(),
            materialize_failed: HashSet::new(),
            crashes: HashMap::new(),
            worktree,
            _state: state,
        }
    }

    fn split(&mut self) {
        self.session.worktrees[0].tabs[0]
            .center
            .split(LEAF, crate::center::Dir::Row, SIBLING);
        self.panes.insert_test_pane(SIBLING);
    }

    fn materialize(&mut self) {
        let spec = crate::agent::LaunchSpec {
            argv: vec!["/bin/sh".into()],
            cwd: None,
            env: Vec::new(),
            secret_env_file: None,
            backend: "host".into(),
            warnings: Vec::new(),
            degraded: false,
            remote: false,
            provider_sandbox: false,
        };
        let path = self.worktree.path().to_str().unwrap().to_string();
        self.panes
            .materialize_with_specs(
                &thegn_core::config::Config::default(),
                &mut self.session.worktrees[0].tabs[0],
                &path,
                &[(LEAF, spec)],
                crate::layout::compute(160, 40, true, true).center,
                &[],
                crate::provider_route::ProviderPaneRoutes::default(),
            )
            .unwrap();
        assert!(self.panes.table.contains_key(&LEAF));
    }

    /// Run the relay (paused time skips its backoff) until the pane exits.
    async fn relay_exit(&mut self) -> Option<i32> {
        loop {
            match self.rx.recv().await.unwrap() {
                PaneEvent::Exit(LEAF, code) => return code,
                PaneEvent::Output(LEAF, bytes) => {
                    self.panes.table.get_mut(&LEAF).unwrap().feed(&bytes);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
    }

    /// Attach the reachable session and consume its replay.
    async fn attach_live(&mut self) {
        self.source.reachable.store(true, Ordering::SeqCst);
        self.materialize();
        match self.rx.recv().await.unwrap() {
            PaneEvent::Output(LEAF, bytes) => {
                self.panes.table.get_mut(&LEAF).unwrap().feed(&bytes);
            }
            other => panic!("expected the original session, got {other:?}"),
        }
    }

    /// Drop the live session's transport and refuse every reattach.
    fn cut_transport(&mut self) {
        self.source.reachable.store(false, Ordering::SeqCst);
        self.source.live.lock().unwrap().clear();
    }

    fn set_pane_age(&mut self, secs: u64) {
        let at = Instant::now()
            .checked_sub(Duration::from_secs(secs))
            .expect("test machine uptime must exceed the pane age");
        self.panes.set_spawn_time_for_test(LEAF, at);
    }

    /// One startup-watchdog check on a LOCAL tab still showing the shell-wait
    /// splash (8 s deadline). It must not fire.
    fn watchdog_tick(&mut self) {
        self.model.load_steps = vec![crate::chrome::LoadStep {
            label: "shell".into(),
            state: crate::chrome::StepState::Active,
            detail: None,
            kind: crate::chrome::StepKind::Shell,
            started_at: None,
            took: None,
            progress: None,
        }];
        let mut fired = HashSet::new();
        crate::handlers::startup_watchdog::tick(
            &mut crate::handlers::startup_watchdog::StartupWatchdogCtx {
                panes: &mut self.panes,
                session: &mut self.session,
                model: &mut self.model,
                cfg: &thegn_core::config::Config::default(),
                center: crate::layout::compute(160, 40, true, true).center,
                loading_state: &mut Default::default(),
                loading_remote: &mut HashMap::from([(("app/wt".to_string(), 0), false)]),
                shell_watchdog_fired: &mut fired,
                shell_watchdog_extended: &mut HashSet::new(),
                degraded_at: &mut HashMap::new(),
                center_dormant: &mut false,
                need_relayout: &mut false,
                dirty: &mut false,
            },
        );
        assert!(fired.is_empty(), "the watchdog took a saved session's pane");
        assert!(self.panes.table.contains_key(&LEAF));
        let tab = &self.session.worktrees[0].tabs[0];
        assert_eq!(tab.center.pane_ids(), vec![LEAF]);
    }

    fn handle_exit(&mut self, code: Option<i32>, age_secs: u64) -> bool {
        self.set_pane_age(age_secs);
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let cfg = thegn_core::config::Config::default();
        let notify = crate::notify::NotifyState::new(
            cfg.notifications.clone(),
            String::new(),
            waker.clone(),
        );
        let writer = crate::frame_writer::FrameWriter::spawn_with(false, false, |_| {}, |_| Ok(()));
        handle_exit(
            &mut DrainCtx {
                session: &mut self.session,
                workspace_pool: &mut self.pool,
                panes: &mut self.panes,
                model: &mut self.model,
                sb: &mut SidebarState::default(),
                focus: &mut Default::default(),
                keymap_config: &cfg,
                current_config: &cfg,
                chrome_center: crate::layout::compute(160, 40, true, true).center,
                cols: 160,
                rows: 40,
                visible: &HashSet::new(),
                dirty_panes: &mut HashSet::new(),
                dirty: &mut false,
                need_relayout: &mut false,
                drawer: &mut None,
                drawer_runtime: &mut DrawerRuntime::default(),
                corner: &mut None,
                corner_name: &mut None,
                corner_kitty: false,
                corner_relay: &mut crate::kitty_relay::KittyRelay::new(),
                corner_gfx: &mut Vec::new(),
                pending_corner_oob: &mut Default::default(),
                corner_occluded: &mut false,
                supervisor: &mut crate::pins::PinSupervisor::new(false, 0.2),
                loading_state: &mut Default::default(),
                loading_remote: &mut HashMap::new(),
                loading_retired: &mut HashSet::new(),
                materialize_inflight: &mut HashSet::new(),
                materialize_failed: &mut self.materialize_failed,
                prewarm_inflight: &mut HashSet::new(),
                prewarm_failed: &mut HashSet::new(),
                halt_dismissed: &mut HashSet::new(),
                creating_tabs: &mut HashSet::new(),
                respawn_crash_count: &mut self.crashes,
                shell_watchdog_fired: &mut HashSet::new(),
                shell_watchdog_extended: &mut HashSet::new(),
                pending_connect_failures: &mut HashMap::new(),
                degraded_at: &mut HashMap::new(),
                center_dormant: &mut false,
                shutdown: &Default::default(),
                event_bus: &thegn_core::event_bus::EventBus::new(),
                notify_state: &notify,
                preview: &mut crate::preview::PreviewSupervisor::new(),
                writer: &writer,
                waker: &waker,
            },
            LEAF,
            code,
        )
    }

    /// The whole outage: a failed attach, then a retry once reachable. The
    /// layout is saved while the attach is pending and after it gave up.
    async fn fail_then_recover(&mut self) {
        self.materialize();
        crate::snapshot::capture_pane_state(&mut self.session, &self.panes);
        let code = self.relay_exit().await;
        crate::snapshot::capture_pane_state(&mut self.session, &self.panes);
        assert!(self.handle_exit(code, 10), "the loop must retry the leaf");
        let tab = &self.session.worktrees[0].tabs[0];
        assert!(tab.center.pane_ids().contains(&LEAF), "the leaf stays");
        assert_eq!(tab.pane_sessions[&LEAF].session, "warm-1");
        assert!(tab.pane_cmds.contains_key(&LEAF));
        assert_eq!(tab.pane_scrollback[&LEAF], "saved history");
        assert_eq!(self.model.status, SESSION_UNREACHABLE);

        self.source.reachable.store(true, Ordering::SeqCst);
        self.materialize();
        match self.rx.recv().await.unwrap() {
            PaneEvent::Output(LEAF, bytes) => assert_eq!(bytes, b"replayed"),
            other => panic!("expected the original session, got {other:?}"),
        }
        assert_eq!(*self.source.attached.lock().unwrap(), ["warm-1"]);
        assert_eq!(self.source.opens.load(Ordering::SeqCst), 0);
        assert_eq!(
            *self.source.health.lock().unwrap(),
            [true],
            "an exhausted attach must not divert the retry to the CLI route"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn unreachable_sole_pane_reattaches_its_original_session() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    Harness::new(GroupKind::Branch).fail_then_recover().await;
}

#[tokio::test(start_paused = true)]
async fn unreachable_split_pane_reattaches_its_original_session() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    h.split();
    h.fail_then_recover().await;
}

#[tokio::test(start_paused = true)]
async fn unreachable_terminal_is_not_closed() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    Harness::new(GroupKind::Terminal).fail_then_recover().await;
}

#[tokio::test(start_paused = true)]
async fn unreachable_parked_terminal_keeps_its_record() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Terminal);
    h.materialize();
    let code = h.relay_exit().await;
    let parked = crate::workspace_pool::ResidentWorkspace {
        worktrees: std::mem::take(&mut h.session.worktrees),
        active: 0,
    };
    h.pool.stash("/repo".into(), parked, &mut h.panes);
    h.handle_exit(code, 10);
    let group = h.pool.resident_groups().next().expect("terminal stays");
    assert_eq!(group.tabs[0].pane_sessions[&LEAF].session, "warm-1");
}

/// A split whose attach is refused at once stops retrying, record intact.
#[tokio::test(start_paused = true)]
async fn split_pane_refused_at_once_stops_retrying() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    h.split();
    for retry in [true, true, false] {
        h.materialize();
        let code = h.relay_exit().await;
        assert_eq!(code, None);
        assert_eq!(h.handle_exit(code, 0), retry, "the third failure gives up");
    }
    assert!(h.materialize_failed.contains(&("app/wt".into(), 0)));
    let tab = &h.session.worktrees[0].tabs[0];
    assert_eq!(tab.pane_sessions[&LEAF].session, "warm-1");
}

/// The startup watchdog leaves a pending attach alone past its deadline, and
/// also in the moment between the attach and its replay.
#[tokio::test(start_paused = true)]
async fn pending_attach_outlives_the_startup_watchdog() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    h.materialize();
    h.set_pane_age(9);
    // Inside the relay's retries: the attach has neither landed nor given up.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        h.panes.table[&LEAF].session_reach(),
        SessionReach::Attaching
    );
    h.watchdog_tick();

    h.source.reachable.store(true, Ordering::SeqCst);
    let event = h.rx.recv().await.unwrap();
    h.watchdog_tick();
    match event {
        PaneEvent::Output(LEAF, bytes) => assert_eq!(bytes, b"replayed"),
        other => panic!("expected the original session, got {other:?}"),
    }
    assert_eq!(*h.source.attached.lock().unwrap(), ["warm-1"]);
    assert_eq!(h.source.opens.load(Ordering::SeqCst), 0);
}

/// The host proved the session absent, and the replacement's open failed
/// without saying whether it started. The leaf stays, but neither id is worth
/// a retry and materialize must not open another shell there.
#[tokio::test(start_paused = true)]
async fn absent_session_with_an_unknown_replacement_holds_its_leaf() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    h.split();
    h.attach_live().await;
    h.source.absent.store(true, Ordering::SeqCst);
    h.cut_transport();
    let code = h.relay_exit().await;
    assert_eq!(code, None);
    assert_eq!(h.source.opens.load(Ordering::SeqCst), 1);
    assert!(!h.handle_exit(code, 10), "nothing may be retried");
    let tab = &h.session.worktrees[0].tabs[0];
    assert_eq!(tab.center.pane_ids(), vec![LEAF, SIBLING]);
    assert!(tab.pane_sessions.is_empty());
    // The automatic materialize pass kicks only what `missing_leaves` names.
    assert!(h.panes.missing_leaves(tab).is_empty());
    assert_eq!(h.source.opens.load(Ordering::SeqCst), 1);
}

/// A split pane whose live session drops exits without a code. Its leaf, its
/// sibling and its session record all stay for the reattach.
#[tokio::test(start_paused = true)]
async fn live_split_pane_that_loses_its_transport_keeps_its_leaf() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    h.split();
    h.attach_live().await;
    h.cut_transport();
    let code = h.relay_exit().await;
    assert_eq!(code, None);
    assert!(h.handle_exit(code, 10), "the loop must retry the leaf");
    let tab = &h.session.worktrees[0].tabs[0];
    assert_eq!(tab.center.pane_ids(), vec![LEAF, SIBLING]);
    assert_eq!(tab.pane_sessions[&LEAF].session, "warm-1");
    assert_eq!(h.source.opens.load(Ordering::SeqCst), 0);
}

/// Output of a session that was live is real history, even when it starts with
/// the relay's own error text.
#[tokio::test(start_paused = true)]
async fn lost_session_keeps_history_that_starts_like_an_attach_error() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    *h.source.replay.lock().unwrap() =
        Some(b"[native exec failed: earlier]\r\nreal output\r\n".to_vec());
    h.attach_live().await;
    h.cut_transport();
    let code = h.relay_exit().await;
    assert_eq!(code, None);
    assert!(h.handle_exit(code, 10));
    let tab = &h.session.worktrees[0].tabs[0];
    assert_eq!(tab.pane_sessions[&LEAF].session, "warm-1");
    assert!(tab.pane_scrollback[&LEAF].contains("real output"));
}

/// Poll the dispatch row: the exit handler writes it on a blocking thread.
fn wait_for_dispatch(
    id: i64,
    ready: impl Fn(&thegn_core::issue::AgentDispatch) -> bool,
) -> thegn_core::issue::AgentDispatch {
    for _ in 0..500 {
        let row = isolated_test_db().get_dispatch(id).unwrap();
        let row = row.expect("dispatch row");
        if ready(&row) {
            return row;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("dispatch row {id} never reached the expected state");
}

/// An outage neither ends the worktree session nor loses the pane's dispatch
/// row; the real exit after the reattach does both jobs.
#[tokio::test(start_paused = true)]
async fn exit_after_recovery_stamps_the_dispatch_and_ends_the_session() {
    use crate::worktree_lifecycle::{session_end_once, session_start_once};

    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    let worktree = h.worktree.path().to_path_buf();
    let path = worktree.to_str().unwrap().to_string();
    let cfg = thegn_core::config::Config::default();
    let row = isolated_test_db()
        .put_agent_dispatch(thegn_core::issue::NewDispatch::new(
            "linear:THE-1",
            &path,
            "claude",
        ))
        .unwrap();
    assert!(session_start_once(&cfg, &worktree, None).unwrap());

    h.materialize();
    h.panes.dispatch_panes.insert(LEAF, row);
    let code = h.relay_exit().await;
    assert!(h.handle_exit(code, 10));
    let bound = wait_for_dispatch(row, |r| r.session_id.as_deref() == Some("warm-1"));
    assert_eq!(bound.exited_at_ms, None, "an outage is not an exit");
    assert!(
        !session_start_once(&cfg, &worktree, None).unwrap(),
        "the worktree session must still be open"
    );

    h.attach_live().await;
    let frames = h.source.live.lock().unwrap()[0].0.clone();
    frames.try_send(ExecFrame::Exit(0)).unwrap();
    let code = h.relay_exit().await;
    assert_eq!(code, Some(0));
    h.handle_exit(code, 10);
    let done = wait_for_dispatch(row, |r| r.exited_at_ms.is_some());
    assert_eq!(done.exit_code, Some(0));
    assert!(
        !session_end_once(&cfg, &worktree, None).unwrap(),
        "the real exit must already have ended the worktree session"
    );
}

/// A real exit still forgets the session.
#[tokio::test(start_paused = true)]
async fn real_exit_still_forgets_the_session() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    assert!(h.handle_exit(Some(1), 10));
    assert!(h.session.worktrees[0].tabs[0].pane_sessions.is_empty());
}

/// A real exit still drops a split leaf.
#[tokio::test(start_paused = true)]
async fn real_exit_still_removes_a_split_leaf() {
    if !crate::platform::sound_process::test_support::UNIX {
        return;
    }
    let mut h = Harness::new(GroupKind::Branch);
    h.split();
    assert!(!h.handle_exit(Some(0), 10));
    let tab = &h.session.worktrees[0].tabs[0];
    assert_eq!(tab.center.pane_ids(), vec![SIBLING]);
    assert!(tab.pane_sessions.is_empty());
}
