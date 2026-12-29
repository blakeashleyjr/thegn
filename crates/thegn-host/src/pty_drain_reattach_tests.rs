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

/// A session host that refuses every attach until `reachable` is set.
#[derive(Default)]
struct FlakySource {
    reachable: AtomicBool,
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
            frames_tx
                .try_send(ExecFrame::Stdout(b"replayed".to_vec()))
                .unwrap();
            self.live.lock().unwrap().push((frames_tx, control_rx));
            Ok(ExecSession {
                frames,
                control,
                session_id,
            })
        })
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

    fn handle_exit(&mut self, code: Option<i32>, age_secs: u64) -> bool {
        let at = Instant::now()
            .checked_sub(Duration::from_secs(age_secs))
            .expect("test machine uptime must exceed the pane age");
        self.panes.set_spawn_time_for_test(LEAF, at);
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

    /// The whole outage: a failed attach, then a retry once reachable.
    async fn fail_then_recover(&mut self) {
        self.materialize();
        let code = self.relay_exit().await;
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
    assert!(h.handle_exit(None, 0));
    assert!(h.handle_exit(None, 0));
    assert!(!h.handle_exit(None, 0), "the third fast failure gives up");
    assert!(h.materialize_failed.contains(&("app/wt".into(), 0)));
    let tab = &h.session.worktrees[0].tabs[0];
    assert_eq!(tab.pane_sessions[&LEAF].session, "warm-1");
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
