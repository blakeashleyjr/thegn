//! A time-driven topic's refresh timer exists only while the topic has a
//! subscriber, and is a single armed deadline (never a repeating interval that
//! outlives its subscribers). The 0%-idle contract for `weather` and every
//! topic like it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use thegn_core::control_wire::EventFrame;
use thegn_core::view::TopicId;
use tokio::sync::broadcast;

use super::{Built, TopicBuilder, ViewHub, ci_section};

/// Counts builds and asks for a rebuild shortly after each one.
struct Ticking {
    builds: AtomicUsize,
    refresh: Option<Duration>,
}

impl TopicBuilder for Ticking {
    fn build<'a>(&'a self, _topic: &'a TopicId) -> BoxFuture<'a, Built> {
        Box::pin(async move {
            let n = self.builds.fetch_add(1, Ordering::SeqCst);
            // A different body each time, so every rebuild publishes.
            Built::Body(format!("{{\"n\":{n}}}"))
        })
    }

    fn next_refresh(&self, _topic: &TopicId) -> Option<Duration> {
        self.refresh
    }
}

fn hub(builder: &Arc<Ticking>) -> ViewHub {
    let (events, _) = broadcast::channel::<Arc<EventFrame>>(16);
    let hub = ViewHub::new(events);
    hub.bind(builder.clone());
    hub
}

/// `sessions` is the registry row with the shortest pacing (100 ms), so a
/// 30 ms refresh is limited by pacing, not by the sleep.
const TOPIC: TopicId = TopicId::Sessions;

#[tokio::test]
async fn no_subscriber_means_no_task_and_no_timer() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: Some(Duration::from_millis(30)),
    });
    let hub = hub(&builder);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(hub.active_topics(), 0, "no subscriber, no topic task");
    assert_eq!(builder.builds.load(Ordering::SeqCst), 0, "and no build");
}

#[tokio::test]
async fn the_timer_runs_while_subscribed_and_stops_with_the_last_subscriber() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: Some(Duration::from_millis(30)),
    });
    let hub = hub(&builder);
    let sub = hub.connect();
    sub.control.subscribe(&[TOPIC]);
    tokio::time::sleep(Duration::from_millis(700)).await;
    let while_subscribed = builder.builds.load(Ordering::SeqCst);
    assert!(
        while_subscribed >= 3,
        "the refresh timer rebuilt the topic ({while_subscribed} builds)"
    );

    sub.control.unsubscribe(&[TOPIC]);
    assert_eq!(hub.active_topics(), 0, "the last unsubscribe ends the task");
    let at_unsubscribe = builder.builds.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        at_unsubscribe,
        "no timer outlives the subscriber"
    );
}

#[tokio::test]
async fn a_topic_without_a_refresh_is_never_rebuilt_on_its_own() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    let sub = hub.connect();
    sub.control.subscribe(&[TOPIC]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        1,
        "one build on subscribe, then it waits for a poke"
    );
}

#[tokio::test]
async fn a_refresh_rebuilds_a_time_driven_topic_and_a_resubscribe_does_not() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    let sub = hub.connect();
    // `metrics` is time-driven with a 1 s build spacing.
    sub.control.subscribe(&[TopicId::Metrics]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        1,
        "built on subscribe"
    );

    // Subscribing again only resends the current snapshot.
    sub.control.subscribe(&[TopicId::Metrics]);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        1,
        "a re-subscribe is not a refresh"
    );

    // A refresh asks for a fresh build; the service spaces it by the registry
    // row rather than running it at once.
    sub.control.refresh(&[TopicId::Metrics]);
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        2,
        "the refresh rebuilt the topic"
    );
}

/// `pipeline` and `shares` are database-backed and carry no clock: an idle
/// subscriber must cost nothing (no builds, no wakes), a poke must rebuild
/// exactly the poked topic, and a client's refresh must reach them.
#[tokio::test]
async fn pipeline_and_shares_have_no_periodic_wake_and_follow_pokes() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    assert!(
        !super::spec_for(&TopicId::Pipeline).unwrap().time_driven
            && !super::spec_for(&TopicId::Shares).unwrap().time_driven,
        "neither topic arms a refresh timer"
    );
    let sub = hub.connect();
    sub.control.subscribe(&[TopicId::Pipeline, TopicId::Shares]);
    // Three registry `min_interval`s and then some: a one-second timer (the
    // old design) would have rebuilt both topics a couple of times by now.
    tokio::time::sleep(Duration::from_millis(3200)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        2,
        "one build per topic on subscribe and nothing after: an idle subscriber does not wake"
    );

    hub.poke(&TopicId::Pipeline);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        3,
        "a poke rebuilds the poked topic and only it"
    );

    sub.control.refresh(&[TopicId::Shares]);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        4,
        "a client refresh reaches a database-backed topic"
    );

    sub.control
        .unsubscribe(&[TopicId::Pipeline, TopicId::Shares]);
    assert_eq!(hub.active_topics(), 0, "no subscriber, no topic task");
    let after = builder.builds.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(builder.builds.load(Ordering::SeqCst), after);
}

#[tokio::test]
async fn a_refresh_of_an_event_driven_or_unheld_topic_does_nothing() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    let sub = hub.connect();
    sub.control.subscribe(&[TOPIC]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    sub.control.refresh(&[TOPIC, TopicId::Usage]);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        1,
        "a topic that follows events is not rebuilt by a refresh, and a topic \
         nobody holds is not started by one"
    );
    assert_eq!(hub.active_topics(), 1);
}

#[test]
fn the_registry_marks_time_driven_and_user_level_topics() {
    let marked = |pick: fn(&super::TopicSpec) -> bool| -> Vec<&'static str> {
        super::REGISTRY
            .iter()
            .filter(|spec| pick(spec))
            .map(|spec| spec.kind)
            .collect()
    };
    // The panel PR and CI sections poll the forge (no daemon event announces a
    // remote change), so they are time-driven alongside the user-level feeds.
    assert_eq!(
        marked(|spec| spec.time_driven),
        [
            "panel:pr",
            "panel:review",
            "panel:ci",
            "metrics",
            "weather",
            "usage",
            "calendar",
            "containers",
            "lead",
            "plugins"
        ]
    );
    assert_eq!(
        marked(|spec| spec.user_level),
        [
            "config",
            "weather",
            "usage",
            "notifications",
            "calendar",
            "shares",
            "lead",
            "plugins"
        ]
    );
}

#[test]
fn ci_view_publishes_job_ids_and_provider_control_flags() {
    let section = ci_section(Ok(thegn_svc::control::CiRunsReply {
        worktree: "/repo/wt".into(),
        runs: serde_json::json!([{
            "id": "42",
            "name": "build",
            "state": "running",
            "jobs": [{ "id": "91", "name": "compile", "state": "fail" }]
        }]),
        discarded_rows: 0,
        source: "cache".into(),
        fetched_at: 1,
        stale_reason: None,
        caps: thegn_svc::control::CiControlCaps {
            trigger: false,
            rerun_all: true,
            rerun_failed: true,
            rerun_failed_or_canceled: false,
            cancel: true,
        },
    }));
    let ci = section.ready().expect("configured CI view");
    assert!(ci.caps.rerun_all && ci.caps.rerun_failed && ci.caps.cancel);
    assert_eq!(ci.runs[0].id, "42");
    assert!(ci.runs[0].can_cancel);
    assert!(!ci.runs[0].can_rerun);
    assert_eq!(ci.runs[0].jobs[0].id, "91");
    assert!(ci.runs[0].jobs[0].can_rerun);
    assert!(!ci.runs[0].jobs[0].can_cancel);
}

/// The git seam, recording every call that reaches it: which method, for which
/// worktree. Reads delegate to the real engine (the worktrees here are
/// deliberately not repositories, so every read degrades to its default).
struct RecordingGit {
    inner: Arc<dyn thegn_svc::git::GitBackend>,
    calls: std::sync::Mutex<Vec<(&'static str, String)>>,
}

impl RecordingGit {
    fn note(&self, method: &'static str, loc: &thegn_core::remote::GitLoc) {
        self.calls
            .lock()
            .unwrap()
            .push((method, loc.path().to_string()));
    }

    fn total(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn glyph_reads_of(&self, path: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, at)| *method == "glyph_reads" && at == path)
            .count()
    }
}

impl thegn_core::seam::Probe for RecordingGit {
    fn probe(&self) -> thegn_core::seam::ProbeReport {
        self.inner.probe()
    }
}

impl thegn_svc::git::GitBackend for RecordingGit {
    fn status(
        &self,
        loc: &thegn_core::remote::GitLoc,
    ) -> anyhow::Result<Vec<thegn_svc::git::FileStatus>> {
        self.note("status", loc);
        self.inner.status(loc)
    }
    fn diff_files(
        &self,
        loc: &thegn_core::remote::GitLoc,
        base: &str,
    ) -> anyhow::Result<Vec<thegn_svc::git::DiffEntry>> {
        self.note("diff_files", loc);
        self.inner.diff_files(loc, base)
    }
    fn branches(
        &self,
        loc: &thegn_core::remote::GitLoc,
    ) -> anyhow::Result<Vec<thegn_svc::git::Branch>> {
        self.note("branches", loc);
        self.inner.branches(loc)
    }
    fn current_branch(&self, loc: &thegn_core::remote::GitLoc) -> anyhow::Result<String> {
        self.note("current_branch", loc);
        self.inner.current_branch(loc)
    }
    fn ahead_behind(
        &self,
        loc: &thegn_core::remote::GitLoc,
    ) -> anyhow::Result<Option<(usize, usize)>> {
        self.note("ahead_behind", loc);
        self.inner.ahead_behind(loc)
    }
    fn glyph_reads(&self, loc: &thegn_core::remote::GitLoc) -> thegn_svc::git::GlyphReads {
        self.note("glyph_reads", loc);
        self.inner.glyph_reads(loc)
    }
    fn glyph_reads_with_submodules(
        &self,
        loc: &thegn_core::remote::GitLoc,
        include_submodules: bool,
    ) -> thegn_svc::git::GlyphReads {
        self.note("glyph_reads", loc);
        self.inner
            .glyph_reads_with_submodules(loc, include_submodules)
    }
    fn worktrees(
        &self,
        root: &std::path::Path,
    ) -> anyhow::Result<Vec<thegn_svc::git::WorktreeInfo>> {
        self.calls
            .lock()
            .unwrap()
            .push(("worktrees", root.to_string_lossy().into_owned()));
        self.inner.worktrees(root)
    }
    fn add_worktree(
        &self,
        root: &std::path::Path,
        branch: &str,
        base: &str,
        path: &std::path::Path,
    ) -> anyhow::Result<()> {
        self.inner.add_worktree(root, branch, base, path)
    }
    fn remove_worktree(
        &self,
        root: &std::path::Path,
        path: &std::path::Path,
        delete_branch: bool,
    ) -> anyhow::Result<()> {
        self.inner.remove_worktree(root, path, delete_branch)
    }
}

/// Wait for `n` frames on a real clock (builds run on blocking threads).
async fn recv_frames(sub: &mut thegn_svc::control::ViewSubscription, n: usize) {
    for _ in 0..n {
        tokio::time::timeout(Duration::from_secs(20), sub.frames.recv())
            .await
            .expect("a frame within 20s")
            .expect("open");
    }
}

/// An idle daemon with `sidebar`, `worktrees` and a worktree's git panel
/// subscribed makes ZERO git calls however long it stays idle, and correctness
/// is kept: a mutating verb's poke (`Panel(worktree)`) or a git-panel rebuild
/// invalidates exactly that worktree's sidebar glyph facts, and the next
/// sidebar build re-reads only it.
///
/// Not `start_paused`: the builds run on real blocking threads, and a paused
/// clock auto-advances past them. The first phase runs in real time; the clock
/// is paused after the subscriptions have their first frames.
#[tokio::test]
async fn an_idle_subscribed_daemon_makes_zero_git_calls() {
    use crate::daemon::in_process::InProcessSeed;
    use thegn_core::config::Config;
    use thegn_core::db::Db;
    use thegn_core::store::WorkspaceStore as _;
    use thegn_core::view::PanelSection;

    let state = crate::daemon::support::IsolatedState::new();
    let recording = Arc::new(RecordingGit {
        inner: thegn_svc::git::backend_for(Default::default()),
        calls: std::sync::Mutex::new(Vec::new()),
    });
    assert!(
        crate::git_handle::install_for_test(recording.clone()),
        "this test owns the process-wide git seam"
    );
    let db = Db::open_memory().expect("in-memory db");
    let paths: Vec<String> = (0..3)
        .map(|n| {
            state
                .root()
                .join(format!("repo/wt{n}"))
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let repo = state.root().join("repo").to_string_lossy().into_owned();
    for path in &paths {
        std::fs::create_dir_all(std::path::Path::new(path).join(".git/refs/heads")).unwrap();
        std::fs::write(
            std::path::Path::new(path).join(".git/HEAD"),
            "ref: refs/heads/main\n",
        )
        .unwrap();
        db.put_worktree("tab", &repo, path, "main", None, None)
            .unwrap();
    }
    let svc = super::DaemonService::new_in_process(InProcessSeed {
        config: Arc::new(Config::default()),
        db: Arc::new(std::sync::Mutex::new(db)),
        socket: state.root().join("ctl").join("c.sock"),
        profile_root: state.root().join("profile"),
    });

    let mut sub = svc.views.connect();
    let wt0 = TopicId::PanelSection {
        worktree: super::worktree_id(&paths[0]),
        section: PanelSection::Git,
    };
    sub.control
        .subscribe(&[TopicId::Sidebar, TopicId::Worktrees]);
    recv_frames(&mut sub, 2).await; // sidebar + worktrees
    sub.control.subscribe(std::slice::from_ref(&wt0));
    recv_frames(&mut sub, 1).await;
    // Let the git panel build, its sidebar rebuild, and the follow-up rebuild
    // from landed glyph reads finish. Each sidebar build is paced by 2s, so
    // settle for more than two pacing floors before pausing the clock.
    tokio::time::sleep(Duration::from_millis(4600)).await;
    let baseline: Vec<usize> = paths.iter().map(|p| recording.glyph_reads_of(p)).collect();
    assert!(
        baseline.iter().all(|reads| *reads >= 1),
        "the sidebar read every worktree through the seam: {baseline:?}"
    );
    assert_eq!(baseline[1], 1, "a worktree nobody poked was read once");
    assert_eq!(baseline[2], 1, "a worktree nobody poked was read once");

    // Idle for ten minutes of paused time: nothing may reach git.
    tokio::task::yield_now().await;
    let before = recording.total();
    tokio::time::pause();
    for _ in 0..10 {
        tokio::time::advance(Duration::from_secs(60)).await;
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    }
    assert_eq!(
        recording.total(),
        before,
        "an idle daemon made git calls: {:?}",
        recording.calls.lock().unwrap()
    );

    // Correctness: a mutating verb pokes the worktree's panel. That drops wt1's
    // glyph facts and the sidebar rebuild re-reads wt1 only.
    svc.views.poke(&TopicId::Panel(paths[1].clone()));
    svc.views.poke(&TopicId::Sidebar);
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(20), async {
        while recording.glyph_reads_of(&paths[1]) <= baseline[1] {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a poked worktree is re-read");
    assert_eq!(
        recording.glyph_reads_of(&paths[0]),
        baseline[0],
        "untouched worktrees keep their facts"
    );
    assert_eq!(
        recording.glyph_reads_of(&paths[2]),
        baseline[2],
        "untouched worktrees keep their facts"
    );

    // The event source: a git-state change made OUTSIDE any verb (a commit
    // typed in a pane moves HEAD/refs) is seen through the watcher, which
    // pokes the sidebar, which re-reads only that worktree.
    let before_event: Vec<usize> = paths.iter().map(|p| recording.glyph_reads_of(p)).collect();
    std::fs::write(
        std::path::Path::new(&paths[2]).join(".git/HEAD"),
        "ref: refs/heads/elsewhere\n",
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while recording.glyph_reads_of(&paths[2]) <= before_event[2] {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("an external HEAD change is re-read through the watcher");
    assert_eq!(recording.glyph_reads_of(&paths[0]), before_event[0]);
}

struct SleepyGit {
    inner: Arc<dyn thegn_svc::git::GitBackend>,
    starts: std::sync::Mutex<Vec<String>>,
    active: AtomicUsize,
    maximum: AtomicUsize,
    /// Wall time spent inside reads, summed over every worker.
    busy: std::sync::Mutex<Duration>,
}

impl SleepyGit {
    fn new() -> Self {
        Self {
            inner: thegn_svc::git::backend_for(Default::default()),
            starts: std::sync::Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            maximum: AtomicUsize::new(0),
            busy: std::sync::Mutex::new(Duration::ZERO),
        }
    }

    fn read(&self, loc: &thegn_core::remote::GitLoc) -> thegn_svc::git::GlyphReads {
        let started = std::time::Instant::now();
        self.starts.lock().unwrap().push(loc.path().to_string());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.maximum.fetch_max(active, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        let result = self.inner.glyph_reads(loc);
        self.active.fetch_sub(1, Ordering::SeqCst);
        *self.busy.lock().unwrap() += started.elapsed();
        result
    }
}

impl thegn_core::seam::Probe for SleepyGit {
    fn probe(&self) -> thegn_core::seam::ProbeReport {
        self.inner.probe()
    }
}

impl thegn_svc::git::GitBackend for SleepyGit {
    fn status(
        &self,
        loc: &thegn_core::remote::GitLoc,
    ) -> anyhow::Result<Vec<thegn_svc::git::FileStatus>> {
        self.inner.status(loc)
    }

    fn diff_files(
        &self,
        loc: &thegn_core::remote::GitLoc,
        base: &str,
    ) -> anyhow::Result<Vec<thegn_svc::git::DiffEntry>> {
        self.inner.diff_files(loc, base)
    }

    fn branches(
        &self,
        loc: &thegn_core::remote::GitLoc,
    ) -> anyhow::Result<Vec<thegn_svc::git::Branch>> {
        self.inner.branches(loc)
    }

    fn current_branch(&self, loc: &thegn_core::remote::GitLoc) -> anyhow::Result<String> {
        self.inner.current_branch(loc)
    }

    fn ahead_behind(
        &self,
        loc: &thegn_core::remote::GitLoc,
    ) -> anyhow::Result<Option<(usize, usize)>> {
        self.inner.ahead_behind(loc)
    }

    fn glyph_reads(&self, loc: &thegn_core::remote::GitLoc) -> thegn_svc::git::GlyphReads {
        self.read(loc)
    }

    fn glyph_reads_with_submodules(
        &self,
        loc: &thegn_core::remote::GitLoc,
        _include_submodules: bool,
    ) -> thegn_svc::git::GlyphReads {
        self.read(loc)
    }

    fn worktrees(
        &self,
        root: &std::path::Path,
    ) -> anyhow::Result<Vec<thegn_svc::git::WorktreeInfo>> {
        self.inner.worktrees(root)
    }

    fn add_worktree(
        &self,
        root: &std::path::Path,
        branch: &str,
        base: &str,
        path: &std::path::Path,
    ) -> anyhow::Result<()> {
        self.inner.add_worktree(root, branch, base, path)
    }

    fn remove_worktree(
        &self,
        root: &std::path::Path,
        path: &std::path::Path,
        delete_branch: bool,
    ) -> anyhow::Result<()> {
        self.inner.remove_worktree(root, path, delete_branch)
    }
}

fn glyph_row(path: String, repo_root: String, position: i64) -> thegn_core::models::WorktreeRow {
    thegn_core::models::WorktreeRow {
        worktree: path,
        branch: "main".into(),
        agent: String::new(),
        created_at: 0,
        repo_root,
        tab_name: String::new(),
        session_name: String::new(),
        location: String::new(),
        position,
        sandbox_backend: None,
        observed_backend: None,
        folder_id: None,
        env_name: None,
        sandbox_profile: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cold_glyph_reads_run_bounded_parallel() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    let sleepy = Arc::new(SleepyGit::new());
    let queue = (0..200)
        .map(|n| {
            (
                glyph_row(format!("/example/worktree-{n}"), "/example/repo".into(), n),
                0,
            )
        })
        .collect();
    let started = std::time::Instant::now();
    super::read_glyphs_in_background(hub.clone(), sleepy.clone(), queue, 4).await;
    let elapsed = started.elapsed();
    // Each read also runs real git, so its cost follows the machine's load.
    // Compare with the summed read time instead of a fixed limit: one reader
    // at a time takes at least `busy`, four take about a quarter of it.
    let busy = *sleepy.busy.lock().unwrap();
    assert!(
        elapsed < busy / 2,
        "reads did not stay parallel: {elapsed:?} elapsed for {busy:?} of reads"
    );
    assert_eq!(sleepy.maximum.load(Ordering::SeqCst), 4);
    assert_eq!(sleepy.starts.lock().unwrap().len(), 200);
    for n in 0..200 {
        assert!(hub.glyph_facts(&format!("/example/worktree-{n}")).is_some());
    }
}

#[test]
fn sidebar_rows_of_one_workspace_share_its_table_entry() {
    let roots = std::collections::BTreeSet::from(["/example/b", "/example/a"].map(String::from));
    let labels = std::collections::HashMap::from([(
        "/example/b".to_string(),
        ("Project B".to_string(), "dir".to_string()),
    )]);
    let table = super::sidebar_workspaces(&roots, &labels);
    assert_eq!(table.len(), 2);
    let index = super::workspace_index(&table, "/example/b").unwrap() as usize;
    assert_eq!(table[index].name, "Project B");
    assert_eq!(table[index].kind, "dir");
    let index = super::workspace_index(&table, "/example/a").unwrap() as usize;
    assert_eq!(table[index].name, "/example/a", "unregistered root");
    assert_eq!(table[index].kind, "repo");
    assert_eq!(super::workspace_index(&table, "/example/c"), None);
}

#[test]
fn glyph_read_order_prioritizes_focused_workspace_then_sessions() {
    let rows = (0..12)
        .map(|n| {
            let root = if n < 4 {
                "/example/focused"
            } else {
                "/example/repo"
            };
            glyph_row(format!("/example/worktree-{n}"), root.into(), n)
        })
        .collect();
    let focused = ["/example/focused".to_string()].into_iter().collect();
    let sessions = (4..8).map(|n| format!("/example/worktree-{n}")).collect();
    let ordered = super::glyph_read_order(rows, &focused, &sessions);
    let paths = ordered
        .iter()
        .map(|row| row.worktree.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        &paths[..4],
        [
            "/example/worktree-0",
            "/example/worktree-1",
            "/example/worktree-2",
            "/example/worktree-3"
        ]
    );
    assert_eq!(
        &paths[4..8],
        [
            "/example/worktree-4",
            "/example/worktree-5",
            "/example/worktree-6",
            "/example/worktree-7"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invalidated_claim_reads_with_the_current_generation_when_dequeued() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    let row = glyph_row("/example/worktree".into(), "/example/repo".into(), 0);
    assert!(hub.claim_glyph_read(&row.worktree));
    hub.register_paths(&[("wt-id".into(), row.worktree.clone())]);
    hub.poke(&TopicId::Panel(row.worktree.clone()));
    let sleepy = Arc::new(SleepyGit::new());

    super::read_glyphs_in_background(
        hub.clone(),
        sleepy,
        vec![(row.clone(), hub.glyph_generation(&row.worktree))],
        1,
    )
    .await;

    assert!(hub.glyph_facts(&row.worktree).is_some());
}

#[test]
fn an_in_flight_read_is_not_claimed_twice_and_invalidation_rejects_it() {
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    let path = "/example/worktree";
    assert!(hub.claim_glyph_read(path));
    assert!(!hub.claim_glyph_read(path));
    assert!(hub.finish_glyph_read(path, 0, Some((1, 2, 3))));
    assert!(hub.claim_glyph_read(path));
    hub.register_paths(&[("wt-id".into(), path.into())]);
    hub.poke(&TopicId::Panel(path.into()));
    assert!(!hub.finish_glyph_read(path, 0, Some((4, 5, 6))));
    assert!(hub.glyph_facts(path).is_none());
    assert!(hub.claim_glyph_read(path));
}

async fn next_sidebar(
    sub: &mut thegn_svc::control::ViewSubscription,
) -> thegn_core::view::SidebarView {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), sub.frames.recv())
            .await
            .expect("a sidebar frame within 10s")
            .expect("the stream is open");
        let body = match frame {
            EventFrame::ViewSnapshot { topic, body, .. }
            | EventFrame::ViewDelta { topic, body, .. }
                if TopicId::parse(&topic) == TopicId::Sidebar =>
            {
                body
            }
            _ => continue,
        };
        return serde_json::from_str(&body).expect("a sidebar body");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cold_sidebar_publishes_before_its_git_reads_finish() {
    use crate::daemon::in_process::InProcessSeed;
    use thegn_core::config::Config;
    use thegn_core::db::Db;
    use thegn_core::store::WorkspaceStore as _;

    let state = crate::testenv::IsolatedState::new();
    let sleepy = Arc::new(SleepyGit::new());
    assert!(crate::git_handle::install_for_test(sleepy.clone()));
    let db = Db::open_memory().expect("in-memory db");
    let repo = state.root().join("repo").to_string_lossy().into_owned();
    let paths = (0..200)
        .map(|n| {
            state
                .root()
                .join(format!("repo/wt{n}"))
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    for path in &paths {
        db.put_worktree("tab", &repo, path, "main", None, None)
            .unwrap();
    }
    let svc = super::DaemonService::new_in_process(InProcessSeed {
        config: Arc::new(Config::default()),
        db: Arc::new(std::sync::Mutex::new(db)),
        socket: state.root().join("ctl").join("c.sock"),
        profile_root: state.root().join("profile"),
    });
    let mut sub = svc.views.connect();
    sub.control.subscribe(&[TopicId::Sidebar]);
    let started = std::time::Instant::now();
    let first = next_sidebar(&mut sub).await;
    assert!(started.elapsed() < Duration::from_millis(1000));
    assert!(first.worktrees.iter().filter(|row| row.git_pending).count() > 100);
    assert_eq!(first.workspaces.len(), 1, "one repo, one table entry");
    assert!(first.worktrees.iter().all(|row| row.workspace == Some(0)));

    let deadline = std::time::Instant::now() + Duration::from_millis(5500);
    while paths
        .iter()
        .any(|path| svc.views.glyph_facts(path).is_none())
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        paths
            .iter()
            .all(|path| svc.views.glyph_facts(path).is_some())
    );
    loop {
        let later = next_sidebar(&mut sub).await;
        if later.worktrees.iter().all(|row| !row.git_pending) {
            break;
        }
    }
}

fn fake_checkout(root: &std::path::Path, name: &str) -> String {
    let wt = root.join(name);
    std::fs::create_dir_all(wt.join(".git/refs/heads")).unwrap();
    std::fs::write(wt.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(wt.join(".git/index"), "i0").unwrap();
    wt.to_string_lossy().into_owned()
}

fn roster_of(paths: &[&String]) -> Vec<(String, String)> {
    paths
        .iter()
        .map(|p| (super::worktree_id(p), (*p).clone()))
        .collect()
}

/// The git facts watcher exists exactly while the sidebar (or a git panel) has
/// subscribers: zero subscribers, no thread; the last unsubscribe stops it.
#[tokio::test]
async fn the_git_watcher_follows_the_sidebar_subscription() {
    let tmp = tempfile::tempdir().unwrap();
    let a = fake_checkout(tmp.path(), "a");
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    hub.register_paths(&roster_of(&[&a]));
    assert!(!hub.git_watch_running(), "a roster alone starts nothing");
    let sub = hub.connect();
    sub.control.subscribe(&[TopicId::Sessions]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !hub.git_watch_running(),
        "a topic that shows no git facts needs no watcher"
    );
    sub.control.subscribe(&[TopicId::Sidebar]);
    assert!(hub.git_watch_running(), "the sidebar needs one");
    sub.control.unsubscribe(&[TopicId::Sidebar]);
    assert!(
        !hub.git_watch_running(),
        "the last unsubscribe tears it down"
    );
}

/// A GUI whole-panel subscription includes the Git section. The watcher stays
/// subscribed when another GUI route leaves, then stops on the final leave.
#[tokio::test]
async fn the_whole_panel_route_keeps_the_watcher_until_its_last_git_subscriber_leaves() {
    let tmp = tempfile::tempdir().unwrap();
    let a = fake_checkout(tmp.path(), "a");
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    hub.register_paths(&roster_of(&[&a]));

    let sidebar = hub.connect();
    let panel = hub.connect();
    sidebar.control.subscribe(&[TopicId::Sidebar]);
    panel.control.subscribe(&[TopicId::Panel(a.clone())]);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        hub.git_watch_running(),
        "sidebar and whole-panel route are interested"
    );

    sidebar.control.unsubscribe(&[TopicId::Sidebar]);
    assert!(
        hub.git_watch_running(),
        "the whole-panel Git section still needs the watcher"
    );

    panel.control.unsubscribe(&[TopicId::Panel(a)]);
    assert!(
        !hub.git_watch_running(),
        "the final Git subscriber stops the watcher"
    );
}

/// A git-state file change rebuilds the sidebar and forgets exactly that
/// worktree's cached glyph facts; an idle hub with no events never rebuilds.
#[tokio::test]
async fn a_head_change_rebuilds_the_sidebar_and_forgets_only_that_worktrees_facts() {
    let tmp = tempfile::tempdir().unwrap();
    let a = fake_checkout(tmp.path(), "a");
    let b = fake_checkout(tmp.path(), "b");
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    hub.register_paths(&roster_of(&[&a, &b]));
    let sub = hub.connect();
    sub.control.subscribe(&[TopicId::Sidebar]);
    // Seed after the watcher covers both paths: gaining coverage discards
    // facts cached before it (THE-2499).
    hub.store_glyph_facts(
        [(a.clone(), (1, 0, 0)), (b.clone(), (2, 0, 0))],
        [a.as_str(), b.as_str()],
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let idle_builds = builder.builds.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        builder.builds.load(Ordering::SeqCst),
        idle_builds,
        "no file events, no rebuilds"
    );
    assert_eq!(hub.glyph_facts(&a), Some((1, 0, 0)));

    std::fs::write(
        std::path::Path::new(&a).join(".git/HEAD"),
        "ref: refs/heads/x\n",
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while builder.builds.load(Ordering::SeqCst) == idle_builds
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        builder.builds.load(Ordering::SeqCst) > idle_builds,
        "the HEAD change rebuilt the sidebar"
    );
    assert_eq!(
        hub.glyph_facts(&a),
        None,
        "the affected worktree's facts were dropped"
    );
    assert_eq!(
        hub.glyph_facts(&b),
        Some((2, 0, 0)),
        "the other worktree's were kept"
    );
    sub.control.unsubscribe(&[TopicId::Sidebar]);
    assert!(!hub.git_watch_running());
}

#[tokio::test]
async fn reconnecting_git_coverage_invalidates_facts_from_the_unwatched_interval() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_checkout(tmp.path(), "reconnected");
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    hub.register_paths(&roster_of(&[&path]));
    let sub = hub.connect();

    sub.control.subscribe(&[TopicId::Sidebar]);
    assert!(hub.git_watch_running());
    hub.store_glyph_facts([(path.clone(), (1, 0, 0))], [path.as_str()]);
    assert_eq!(hub.glyph_facts(&path), Some((1, 0, 0)));
    sub.control.unsubscribe(&[TopicId::Sidebar]);
    assert!(!hub.git_watch_running());

    std::fs::write(
        std::path::Path::new(&path).join(".git/HEAD"),
        "ref: refs/heads/changed-while-unwatched\n",
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(hub.glyph_facts(&path), Some((1, 0, 0)));

    sub.control.subscribe(&[TopicId::Sidebar]);
    assert!(hub.git_watch_running());
    assert_eq!(
        hub.glyph_facts(&path),
        None,
        "resuming watcher coverage invalidates the stale cached facts"
    );
    sub.control.unsubscribe(&[TopicId::Sidebar]);
}

#[test]
fn an_invalidation_during_a_blocked_glyph_read_rejects_its_result() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_checkout(tmp.path(), "blocked-read");
    let builder = Arc::new(Ticking {
        builds: AtomicUsize::new(0),
        refresh: None,
    });
    let hub = hub(&builder);
    let generation = hub.glyph_generation(&path);
    let read_started = Arc::new(std::sync::Barrier::new(2));
    let finish_read = Arc::new(std::sync::Barrier::new(2));
    let worker_hub = hub.clone();
    let worker_path = path.clone();
    let worker_started = read_started.clone();
    let worker_finish = finish_read.clone();
    let worker = std::thread::spawn(move || {
        worker_started.wait();
        worker_finish.wait();
        worker_hub.store_glyph_facts_if_current(
            [(worker_path.clone(), generation, (3, 0, 0))],
            [worker_path.as_str()],
        )
    });

    read_started.wait();
    hub.poke(&TopicId::Panel(path.clone()));
    finish_read.wait();
    let accepted = worker.join().unwrap();
    assert!(accepted.is_empty(), "the stale read must not be installed");
    assert_eq!(hub.glyph_facts(&path), None);
}
