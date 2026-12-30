//! The TUI's view-stream consumer: the pure decisions (what is wanted, which
//! damage channel, the backoff, the fold into the model) and one end-to-end
//! pass against a real in-process service, on an isolated state root.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use thegn_core::config::Config;
use thegn_core::config::MetricsTarget;
use thegn_core::control_wire::EventFrame;
use thegn_core::store::WorkspaceStore;
use thegn_core::view::{
    MetricHealthView, MetricSampleView, MetricTargetView, MetricsView, SessionsView,
    SidebarFolderView, SidebarView, SidebarWorktreeView, TopicId, ViewOutcome, WeatherReading,
    WeatherView,
};
use thegn_core::weather::{Sky, Units, WeatherSnapshot};
use thegn_ui_core::Waker;

use super::*;
use crate::testenv::IsolatedState;

#[test]
fn restart_daemon_skew_status_names_the_fix_and_migration_behavior() {
    let message = restart_daemon_status(&["views.v1".into()]);
    assert!(message.contains("views.v1"));
    assert!(message.contains("restart the daemon"));
    assert!(message.contains("sessions migrate"));
    assert_eq!(
        restart_daemon_status(&[]),
        restart_daemon_status(&["views.v1".into()])
    );
}

#[test]
fn a_remote_peer_without_the_view_features_is_refused_with_the_server_version() {
    use crate::control_handle::TransportKind;

    let sidebar_only_missing = Skew::Degraded {
        missing: vec!["sidebar.v1".into()],
    };
    // A local daemon carries on without the sidebar stream…
    assert_eq!(
        feature_refusal(&sidebar_only_missing, TransportKind::LocalSocket),
        None
    );
    // …but a remote peer is refused, naming the version to upgrade to.
    let refusal = feature_refusal(&sidebar_only_missing, TransportKind::Remote)
        .expect("a remote peer must offer every view feature");
    assert!(refusal.contains("sidebar.v1"), "{refusal}");
    assert!(
        refusal.contains(crate::control_handle::VIEW_FEATURE_SERVER_VERSION),
        "{refusal}"
    );

    let views_missing = Skew::RestartDaemon {
        missing: vec!["views.v1".into()],
    };
    let local = feature_refusal(&views_missing, TransportKind::LocalSocket).unwrap();
    assert!(local.contains("restart the daemon"), "{local}");
    let remote = feature_refusal(&views_missing, TransportKind::Remote).unwrap();
    assert!(!remote.contains("restart the daemon"), "{remote}");
    assert!(
        remote.contains(&format!(
            "needs thegn >= {}",
            crate::control_handle::VIEW_FEATURE_SERVER_VERSION
        )),
        "{remote}"
    );

    assert_eq!(feature_refusal(&Skew::Ok, TransportKind::Remote), None);
}

#[derive(Default)]
struct Counting(AtomicUsize);

impl Waker for Counting {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn snapshot(place: &str) -> WeatherSnapshot {
    WeatherSnapshot {
        provider: "wttr_in".into(),
        place: place.into(),
        sky: Sky::Partly,
        description: "Partly cloudy".into(),
        temp: 7.5,
        feels_like: 3.0,
        hi: 9.0,
        lo: 2.0,
        humidity_pct: 81,
        wind: 24.0,
        units: Units::Metric,
        fetched_at: thegn_core::util::now(),
        forecast: Vec::new(),
    }
}

/// A config with optional service-backed widgets disabled (usage is on by
/// default, so it is turned off here), hosted in-process: sidebar topics remain
/// wanted and the daemon path would start a real daemon.
fn bare_cfg() -> Config {
    let mut cfg = Config::default();
    cfg.daemon.enabled = false;
    cfg.usage.enabled = false;
    cfg
}

fn weather_cfg() -> Config {
    let mut cfg = bare_cfg();
    cfg.weather.enabled = true;
    cfg.weather.location = "Oslo".into();
    cfg
}

// --- pure decisions -----------------------------------------------------------

#[test]
fn nothing_is_wanted_until_a_widget_needs_a_topic() {
    let sidebar = [TopicId::Sidebar, TopicId::Worktrees, TopicId::Sessions];
    assert_eq!(wanted_topics(&bare_cfg()), sidebar);
    let mut with_usage = sidebar.to_vec();
    with_usage.push(TopicId::Usage);
    assert_eq!(wanted_topics(&Config::default()), with_usage);
    assert_eq!(
        wanted_topics(&weather_cfg()),
        [
            TopicId::Sidebar,
            TopicId::Worktrees,
            TopicId::Sessions,
            TopicId::Weather
        ]
    );
    let mut off = weather_cfg();
    off.weather.enabled = false;
    assert_eq!(wanted_topics(&off), sidebar);
    let mut both = weather_cfg();
    both.metrics
        .targets
        .push(metrics_target("http://127.0.0.1:1/metrics"));
    assert_eq!(
        wanted_topics(&both),
        [
            TopicId::Sidebar,
            TopicId::Worktrees,
            TopicId::Sessions,
            TopicId::Weather,
            TopicId::Metrics
        ]
    );
    both.usage.enabled = true;
    assert_eq!(
        wanted_topics(&both),
        [
            TopicId::Sidebar,
            TopicId::Worktrees,
            TopicId::Sessions,
            TopicId::Weather,
            TopicId::Metrics,
            TopicId::Usage
        ]
    );
}

/// Model-proxy budget alerts ride the usage topic's build: with usage
/// tracking off but `[model_proxy.budget]` on, the topic must stay wanted or
/// the daemon never arms the budget poll (the lost
/// `proxy_budget_poll_remains_armed_when_usage_tracking_is_off`).
#[test]
fn proxy_budget_alerts_keep_the_usage_topic_wanted_with_usage_off() {
    let mut cfg = bare_cfg();
    cfg.model_proxy.enabled = true;
    cfg.model_proxy.budget.enabled = true;
    assert!(wanted_topics(&cfg).contains(&TopicId::Usage));
    assert!(crate::daemon::view_usage::next_refresh(&cfg).is_some());
    // Either half alone is not enough.
    cfg.model_proxy.budget.enabled = false;
    assert!(!wanted_topics(&cfg).contains(&TopicId::Usage));
    cfg.model_proxy.budget.enabled = true;
    cfg.model_proxy.enabled = false;
    assert!(!wanted_topics(&cfg).contains(&TopicId::Usage));
}

#[test]
fn sidebar_fold_is_narrow_idempotent_and_last_good() {
    let mut row = crate::sidebar::SidebarRow::base(
        crate::sidebar::RowKind::Worktree,
        1,
        "hydrated label",
        "app",
    );
    row.worktree_path = Some("/repo/feat".into());
    row.branch = Some("hydrated branch".into());
    row.git = Some(crate::sidebar::GitGlyphs {
        add: thegn_svc::git::DiffCount::Exact(12),
        del: thegn_svc::git::DiffCount::Exact(3),
        branch_diff: Some((
            thegn_svc::git::DiffCount::Exact(8),
            thegn_svc::git::DiffCount::Exact(2),
        )),
        submodule_dirty: true,
        jj: true,
        ..crate::sidebar::GitGlyphs::default()
    });
    row.pin_key = "app/feat".into();
    row.active = true;
    row.visible = false;
    let mut rows = vec![row];
    let body = SidebarView {
        workspaces: Vec::new(),
        worktrees: vec![SidebarWorktreeView {
            id: "wt_0000000000000000".into(),
            path: "/repo/feat".into(),
            workspace: None,
            workspace_slug: "app".into(),
            workspace_name: "repo".into(),
            workspace_kind: "repo".into(),
            tab_name: "app/a".into(),
            repo_root: "/repo".into(),
            branch: "feat".into(),
            location: String::new(),
            env_name: Some("dev".into()),
            sandbox_backend: Some("bwrap".into()),
            sandbox_profile: Some("locked".into()),
            env_degraded: false,
            external: false,
            dirty: 2,
            ahead: 3,
            behind: 4,
            git_pending: false,
            pr: Some(thegn_core::view::SidebarPrView {
                number: 22,
                state: "OPEN".into(),
            }),
            ci: Some("fail".into()),
            tier: None,
            pinned: None,
            folder: Some("wip".into()),
        }],
        folders: vec![SidebarFolderView {
            repo_root: "/repo".into(),
            name: "wip".into(),
            folder_id: 2,
            position: 1,
        }],
        templates: vec!["default".into()],
        truncated: false,
    };
    assert!(apply_sidebar(&mut rows, &body));
    let row = &rows[0];
    assert_eq!(row.label, "hydrated label");
    assert_eq!(row.branch.as_deref(), Some("hydrated branch"));
    let glyphs = row.git.unwrap();
    assert_eq!(glyphs.ahead, 3);
    assert_eq!(glyphs.behind, 4);
    assert!(glyphs.dirty);
    assert_eq!(glyphs.add, thegn_svc::git::DiffCount::Exact(12));
    assert_eq!(glyphs.del, thegn_svc::git::DiffCount::Exact(3));
    assert_eq!(
        glyphs.branch_diff,
        Some((
            thegn_svc::git::DiffCount::Exact(8),
            thegn_svc::git::DiffCount::Exact(2)
        ))
    );
    assert!(glyphs.submodule_dirty && glyphs.jj);
    assert_eq!(row.pr_number, Some(22));
    assert_eq!(row.ci_state, Some(crate::sidebar::CiBadge::Fail));
    assert_eq!(row.env_name.as_deref(), Some("dev"));
    assert_eq!(row.sandbox_backend.as_deref(), Some("bwrap"));
    assert_eq!(row.sandbox_profile.as_deref(), Some("locked"));
    assert!(row.active && !row.visible, "seat state is not overwritten");
    assert!(
        !apply_sidebar(&mut rows, &body),
        "identical delivery is inert"
    );
    assert!(!apply_sidebar(&mut rows, &SidebarView::default()));
    let mut truncated = body.clone();
    truncated.truncated = true;
    assert!(!apply_sidebar(&mut rows, &truncated));
    assert_eq!(
        rows[0].label, "hydrated label",
        "empty body retains last good"
    );
}

#[test]
fn complete_sidebar_snapshots_rebuild_tree_membership_and_keep_provider_state() {
    let mut model = crate::chrome::FrameModel {
        sidebar_workspaces: vec![("app".into(), "repo".into(), "repo".into(), "/repo".into())],
        ..crate::chrome::FrameModel::default()
    };
    let first = SidebarView {
        worktrees: vec![
            sidebar_worktree("/repo/a", "a"),
            sidebar_worktree("/repo/b", "b"),
        ],
        ..SidebarView::default()
    };
    assert!(apply_sidebar_tree_inputs(&mut model, &first));
    // The dormant workspace always renders its `home` row; these assertions
    // are about the registry rows the snapshot supplies.
    let registered = |row: &&crate::sidebar::SidebarRow| {
        row.kind == crate::sidebar::RowKind::Worktree && row.label != "home"
    };
    let session = crate::session::Session::default();
    let mut view = crate::sidebar::ViewState::default();
    let mut rows = crate::sidebar::build_rows(
        &session,
        &model.sidebar_workspaces,
        &view,
        &crate::sidebar::SidebarStatus::default(),
        &model.sidebar_db_worktrees,
        &model.sidebar_db_folders,
        &model.sidebar_db_terminals,
    );
    assert_eq!(rows.iter().filter(registered).count(), 2);

    view.collapsed.insert("app".into());
    rows = crate::sidebar::build_rows(
        &session,
        &model.sidebar_workspaces,
        &view,
        &crate::sidebar::SidebarStatus::default(),
        &model.sidebar_db_worktrees,
        &model.sidebar_db_folders,
        &model.sidebar_db_terminals,
    );
    assert!(
        rows.iter()
            .any(|row| row.kind == crate::sidebar::RowKind::Worktree && !row.visible)
    );

    let updated = SidebarView {
        worktrees: vec![sidebar_worktree("/repo/b", "renamed")],
        ..SidebarView::default()
    };
    assert!(apply_sidebar_tree_inputs(&mut model, &updated));
    view.collapsed.clear();
    rows = crate::sidebar::build_rows(
        &session,
        &model.sidebar_workspaces,
        &view,
        &crate::sidebar::SidebarStatus::default(),
        &model.sidebar_db_worktrees,
        &model.sidebar_db_folders,
        &model.sidebar_db_terminals,
    );
    assert_eq!(rows.iter().filter(registered).count(), 1);
    assert_eq!(
        rows.iter().find(registered).unwrap().branch.as_deref(),
        Some("renamed")
    );

    let mut provider = sidebar_worktree("/repo/b", "renamed");
    provider.dirty = 1;
    provider.ahead = 4;
    provider.behind = 2;
    provider.env_name = Some("cloud".into());
    provider.sandbox_backend = Some("provider".into());
    provider.sandbox_profile = Some("locked".into());
    provider.env_degraded = true;
    provider.pr = Some(thegn_core::view::SidebarPrView {
        number: 17,
        state: "OPEN".into(),
    });
    provider.ci = Some("pass".into());
    let provider_view = SidebarView {
        worktrees: vec![provider],
        ..SidebarView::default()
    };
    assert!(apply_sidebar(&mut rows, &provider_view));
    let row = rows.iter().find(registered).unwrap();
    assert_eq!(
        row.git.as_ref().map(|git| (git.ahead, git.behind)),
        Some((4, 2))
    );
    assert_eq!(row.env_name.as_deref(), Some("cloud"));
    assert_eq!(row.sandbox_backend.as_deref(), Some("provider"));
    assert_eq!(row.sandbox_profile.as_deref(), Some("locked"));
    assert!(row.env_degraded);
    assert_eq!(row.pr_number, Some(17));
    assert_eq!(row.ci_state, Some(crate::sidebar::CiBadge::Pass));

    let mut external = sidebar_worktree("/repo/b", "renamed");
    external.external = true;
    external.env_degraded = true;
    assert!(apply_sidebar_tree_inputs(
        &mut model,
        &SidebarView {
            worktrees: vec![external],
            ..SidebarView::default()
        }
    ));
    assert!(model.sidebar_db_worktrees[0].external);
    assert!(model.sidebar_db_worktrees[0].env_degraded);

    assert!(apply_sidebar_tree_inputs(
        &mut model,
        &SidebarView::default()
    ));
    assert!(
        model.sidebar_db_worktrees.is_empty(),
        "a complete empty snapshot removes the final row"
    );
    let mut truncated = first.clone();
    truncated.truncated = true;
    assert!(!apply_sidebar_tree_inputs(&mut model, &truncated));
    assert!(
        model.sidebar_db_worktrees.is_empty(),
        "a truncated snapshot preserves the last good state"
    );
}

fn sidebar_worktree(path: &str, branch: &str) -> SidebarWorktreeView {
    SidebarWorktreeView {
        id: path.into(),
        path: path.into(),
        workspace: None,
        workspace_slug: "app".into(),
        workspace_name: "repo".into(),
        workspace_kind: "repo".into(),
        tab_name: format!("app/{branch}"),
        repo_root: "/repo".into(),
        branch: branch.into(),
        location: String::new(),
        env_name: None,
        sandbox_backend: None,
        sandbox_profile: None,
        env_degraded: false,
        external: false,
        dirty: 0,
        ahead: 0,
        behind: 0,
        git_pending: false,
        pr: None,
        ci: None,
        tier: None,
        pinned: None,
        folder: None,
    }
}

#[test]
fn sidebar_and_sessions_topics_route_to_their_rendering_channels() {
    assert_eq!(channel(&TopicId::Sidebar), Channel::Sidebar);
    assert_eq!(channel(&TopicId::Worktrees), Channel::Sidebar);
    assert_eq!(channel(&TopicId::Sessions), Channel::Chrome);
}

#[test]
fn session_snapshots_and_deltas_replace_the_modal_roster_and_reconnect_resnapshots() {
    use thegn_svc::control::SessionInfo;

    fn row(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            ..Default::default()
        }
    }
    fn body(ids: &[&str]) -> String {
        serde_json::to_string(&SessionsView {
            sessions: ids.iter().map(|id| row(id)).collect(),
            truncated: false,
        })
        .expect("session view serializes")
    }
    fn snapshot(epoch: u64, rev: u64, ids: &[&str]) -> EventFrame {
        EventFrame::ViewSnapshot {
            topic: "sessions".into(),
            epoch,
            incarnation: 1,
            rev,
            schema: thegn_core::view::VIEW_SCHEMA,
            stale: false,
            stale_since_ms: None,
            body: body(ids).into(),
        }
    }
    fn delta(epoch: u64, base_rev: u64, rev: u64, ids: &[&str]) -> EventFrame {
        EventFrame::ViewDelta {
            topic: "sessions".into(),
            epoch,
            incarnation: 1,
            base_rev,
            rev,
            body: body(ids).into(),
        }
    }
    fn roster(cache: &thegn_core::view::ViewCache) -> Vec<String> {
        let mut modal = crate::detail::DaemonSessions::Unknown;
        assert!(apply_sessions(&mut modal, cache.sessions()));
        let crate::detail::DaemonSessions::Live(sessions) = modal else {
            panic!("sessions snapshot was not projected to the modal");
        };
        sessions.into_iter().map(|session| session.id).collect()
    }

    let mut cache = thegn_core::view::ViewCache::new();
    assert!(matches!(
        cache.apply(&snapshot(1, 1, &["one", "two"])),
        ViewOutcome::Updated(TopicId::Sessions)
    ));
    assert_eq!(roster(&cache), vec!["one".to_owned(), "two".to_owned()]);
    assert!(matches!(
        cache.apply(&delta(1, 1, 2, &["one", "two", "three"])),
        ViewOutcome::Updated(TopicId::Sessions)
    ));
    assert_eq!(
        roster(&cache),
        vec!["one".to_owned(), "two".to_owned(), "three".to_owned()]
    );
    assert!(matches!(
        cache.apply(&delta(1, 2, 3, &["three", "one", "two"])),
        ViewOutcome::Updated(TopicId::Sessions)
    ));
    assert_eq!(
        roster(&cache),
        vec!["three".to_owned(), "one".to_owned(), "two".to_owned()]
    );
    assert!(matches!(
        cache.apply(&delta(1, 3, 4, &["three", "two"])),
        ViewOutcome::Updated(TopicId::Sessions)
    ));
    assert_eq!(roster(&cache), vec!["three".to_owned(), "two".to_owned()]);

    cache.clear();
    assert!(matches!(
        cache.apply(&snapshot(2, 1, &["reconnected", "two"])),
        ViewOutcome::Updated(TopicId::Sessions)
    ));
    assert_eq!(
        roster(&cache),
        vec!["reconnected".to_owned(), "two".to_owned()]
    );
}

fn metrics_target(url: &str) -> MetricsTarget {
    MetricsTarget {
        name: "svc".into(),
        url: url.into(),
        kind: Default::default(),
        command: Vec::new(),
        metrics: vec!["requests_total".into()],
        labels: Default::default(),
    }
}

#[test]
fn bars_widget_topics_never_ask_for_a_chrome_repaint() {
    // Every masthead/statusbar widget topic is bars damage. When a slice adds
    // its topic to this list the table below must say `Bars` for it.
    assert_eq!(channel(&TopicId::Weather), Channel::Bars);
    // The metrics section lives in the sidebar: that rect only.
    assert_eq!(channel(&TopicId::Metrics), Channel::Sidebar);
    // Usage feeds the badge and the panel section; no narrower channel covers
    // the panel, and the topic changes once per poll interval.
    assert_eq!(channel(&TopicId::Usage), Channel::Chrome);
    // A topic with no entry is the safe, expensive default.
    assert_eq!(channel(&TopicId::Status), Channel::Chrome);
}

#[test]
fn reconnect_backs_off_to_a_ceiling() {
    let delays: Vec<u64> = (0..9)
        .map(|a| reconnect_delay(a).as_millis() as u64)
        .collect();
    assert_eq!(
        delays,
        [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000]
    );
}

#[test]
fn a_weather_body_folds_into_the_model_only_when_it_changes() {
    let reading = |place: &str| WeatherView {
        reading: Some(thegn_core::weather::to_reading(&snapshot(place))),
        truncated: false,
    };
    let mut slot = None;
    assert!(!apply_weather(&mut slot, None), "no body, no change");
    assert!(apply_weather(&mut slot, Some(&reading("Oslo"))));
    assert_eq!(slot.as_ref().map(|s| s.place.as_str()), Some("Oslo"));
    assert!(
        !apply_weather(&mut slot, Some(&reading("Oslo"))),
        "a redelivered identical body repaints nothing"
    );
    assert!(apply_weather(&mut slot, Some(&reading("Bergen"))));
    // Last-good: a body with no reading never blanks the widget.
    let empty = WeatherView {
        reading: None::<WeatherReading>,
        truncated: false,
    };
    assert!(!apply_weather(&mut slot, Some(&empty)));
    assert_eq!(slot.as_ref().map(|s| s.place.as_str()), Some("Bergen"));
}

#[test]
fn a_metrics_body_folds_into_the_model_only_when_it_changes() {
    let body = |value: f64, health: MetricHealthView| MetricsView {
        targets: vec![MetricTargetView {
            name: "svc".into(),
            url: "http://u".into(),
            samples: vec![MetricSampleView {
                name: "requests_total".into(),
                value,
                labels: Default::default(),
            }],
            health,
            error: None,
        }],
        truncated: false,
    };
    let mut state = crate::metrics::MetricsState::default();
    assert!(!apply_metrics(&mut state, None));
    assert!(apply_metrics(
        &mut state,
        Some(&body(1.0, MetricHealthView::Up))
    ));
    assert_eq!(state.targets[0].samples[0].value, 1.0);
    assert_eq!(state.targets[0].health, crate::metrics::MetricHealth::Up);
    assert!(!apply_metrics(
        &mut state,
        Some(&body(1.0, MetricHealthView::Up))
    ));
    assert!(apply_metrics(
        &mut state,
        Some(&body(2.0, MetricHealthView::Stale))
    ));
    assert_eq!(state.targets[0].health, crate::metrics::MetricHealth::Stale);
    assert!(
        apply_metrics(&mut state, Some(&MetricsView::default())),
        "an empty target list clears the section"
    );
    assert!(state.targets.is_empty());
}

// --- the feed against a real in-process service ----------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bare_config_wants_only_the_sidebar_inputs_and_a_settled_feed_never_wakes() {
    let _state = IsolatedState::new();
    let wakes = Arc::new(Counting::default());
    let cfg = bare_cfg();
    // The sidebar tree's daemon-owned inputs are always wanted; no widget
    // topic is subscribed unless its config draws it.
    assert_eq!(
        wanted_topics(&cfg),
        [TopicId::Sidebar, TopicId::Worktrees, TopicId::Sessions]
    );
    let mut feed = ViewFeed::new(&cfg, wakes.clone(), tokio::runtime::Handle::current(), None);
    // The initial snapshots wake the loop; wait for the first one (a loaded
    // machine can take seconds), then until that burst has settled.
    for _ in 0..200 {
        if wakes.0.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(feed.drain());
    }
    let mut last = usize::MAX;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        drop(feed.drain());
        let now = wakes.0.load(Ordering::SeqCst);
        if now == last {
            break;
        }
        last = now;
    }
    let settled = wakes.0.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        settled,
        "a settled feed with nothing changing never wakes the loop"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cached_reading_reaches_the_cache_through_the_stream_and_wakes_the_loop() {
    let _state = IsolatedState::new();
    let cfg = weather_cfg();
    // A fresh cache row: the service answers from it and makes no request.
    let units = cfg
        .weather
        .resolved_units(crate::calendar_docs::CalendarDocs::env_locale().as_deref());
    let key = thegn_core::weather::cache_key(cfg.weather.provider.as_str(), "Oslo", units);
    thegn_core::db::Db::open()
        .expect("open the isolated state db")
        .set_ui_state(
            crate::daemon::view_weather::CACHE_SCOPE,
            &key,
            &serde_json::to_string(&snapshot("Oslo-cached")).expect("serializes"),
        )
        .expect("seed the cache row");

    let wakes = Arc::new(Counting::default());
    let mut feed = ViewFeed::new(&cfg, wakes.clone(), tokio::runtime::Handle::current(), None);
    assert!(matches!(feed.link, Link::Connecting));

    let mut model = crate::chrome::FrameModel::default();
    let applied = pump(&mut feed, &mut model, &wakes, |m| m.weather.is_some()).await;
    assert_eq!(
        model.weather.as_ref().map(|w| w.place.as_str()),
        Some("Oslo-cached")
    );
    // A weather change is a bars frame: no chrome, no sidebar.
    assert!(applied.bars && applied.weather);
    assert!(!applied.chrome && !applied.sidebar);

    // Dropping the last wanted topic releases the connection and the cache.
    feed.set_wanted(Vec::new());
    assert!(matches!(feed.link, Link::Idle));
    assert!(feed.cache().is_empty());
}

/// The loop's behaviour: after a wake, apply what the stream holds; repeat
/// until `done` holds. Returns the union of the damage raised.
async fn pump(
    feed: &mut ViewFeed,
    model: &mut crate::chrome::FrameModel,
    wakes: &Counting,
    done: impl Fn(&crate::chrome::FrameModel) -> bool,
) -> Applied {
    let mut all = Applied::default();
    for _ in 0..500 {
        // The loop drains only after a wake; the test honours that.
        if wakes.0.load(Ordering::SeqCst) > 0 {
            let applied = feed.apply_pending(model);
            all.bars |= applied.bars;
            all.sidebar |= applied.sidebar;
            all.statusbar |= applied.statusbar;
            all.chrome |= applied.chrome;
            all.weather |= applied.weather;
            if applied.sessions.is_some() {
                all.sessions = applied.sessions;
            }
            all.tree |= applied.tree;
            if done(model) {
                return all;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the topic never arrived");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scraped_target_reaches_the_sidebar_state_through_the_stream() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let _state = IsolatedState::new();
    // A one-metric Prometheus endpoint on a loopback port.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            // Read the request before replying: closing a socket with unread
            // request bytes sends a reset that can beat the response to the
            // client.
            let mut request = [0u8; 2048];
            if socket.read(&mut request).await.is_err() {
                return;
            }
            let body = "requests_total 42\n";
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            if socket.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
        }
    });

    let mut cfg = bare_cfg();
    cfg.metrics
        .targets
        .push(metrics_target(&format!("http://{addr}/metrics")));
    let wakes = Arc::new(Counting::default());
    let mut feed = ViewFeed::new(&cfg, wakes.clone(), tokio::runtime::Handle::current(), None);
    let mut model = crate::chrome::FrameModel::default();
    let applied = pump(&mut feed, &mut model, &wakes, |m| {
        !m.metrics.targets.is_empty()
    })
    .await;
    let target = &model.metrics.targets[0];
    assert_eq!(
        target.health,
        crate::metrics::MetricHealth::Up,
        "scrape error: {:?}",
        target.error
    );
    assert_eq!(target.samples[0].value, 42.0);
    // The section appearing reserves sidebar space: chrome, not just the rect.
    assert!(applied.chrome);
}

// --- usage ----------------------------------------------------------------------------

fn usage_body(percent: f32, gathered_at: i64) -> thegn_core::view::UsageView {
    use thegn_core::usage::{AccountUsage, UsageWindow};
    let mut account = AccountUsage::ok(
        "claude",
        "work",
        None,
        vec![UsageWindow::new("5h", percent, Some(1_800_000_000))],
    );
    account.key = "acct".into();
    thegn_core::usage_wire::to_view(&thegn_core::usage_wire::UsageSnapshot {
        accounts: vec![account],
        history: [("acct#5h".to_owned(), vec![(1, percent)])].into(),
        tokens: None,
        proxy_spend: None,
        gathered_at,
    })
}

#[test]
fn a_usage_body_folds_into_the_model_only_when_the_numbers_change() {
    let mut model = crate::chrome::FrameModel::default();
    assert!(apply_usage(&mut model, &usage_body(40.0, 100)));
    assert_eq!(model.usage.len(), 1);
    assert_eq!(model.usage[0].windows[0].used_percent, 40.0);
    assert_eq!(model.usage_history["acct#5h"], [(1, 40.0)]);

    // A poll that finds the same numbers (only the timestamp moved) changes
    // nothing: a five-minute cadence must not be a five-minute repaint source.
    assert!(!apply_usage(&mut model, &usage_body(40.0, 400)));
    assert!(apply_usage(&mut model, &usage_body(55.0, 700)));
    assert_eq!(model.usage[0].windows[0].used_percent, 55.0);
}

#[test]
fn the_transcript_rollup_is_kept_until_a_body_carries_a_new_one() {
    use thegn_core::usage_tokens::TranscriptTokens;
    let mut model = crate::chrome::FrameModel::default();
    let mut with_tokens = usage_body(10.0, 1);
    with_tokens.tokens = Some(thegn_core::view::UsageTokensView {
        total: thegn_core::view::TranscriptTokensView {
            input: 7,
            ..Default::default()
        },
        records: 3,
        skipped: 1,
        ..Default::default()
    });
    assert!(apply_usage(&mut model, &with_tokens));
    let held = model.usage_tokens.clone().expect("rollup applied");
    assert_eq!(held.skipped, 1);
    assert_eq!(
        held.rollup.total,
        TranscriptTokens {
            input: 7,
            ..Default::default()
        }
    );

    // The next poll's body has no rollup yet (the hourly scan has not run
    // again): the model keeps the last one rather than blanking the block.
    assert!(!apply_usage(&mut model, &usage_body(10.0, 2)));
    assert_eq!(model.usage_tokens.as_ref(), Some(&held));
}

#[test]
fn proxy_spend_follows_the_body_exactly() {
    let mut model = crate::chrome::FrameModel::default();
    let mut with_spend = usage_body(10.0, 1);
    with_spend.proxy_spend = Some(thegn_core::view::ProxySpendView::default());
    assert!(apply_usage(&mut model, &with_spend));
    assert!(model.model_proxy_spend.is_some());
    // A disabled proxy (no block in the body) clears the spend block.
    assert!(apply_usage(&mut model, &usage_body(10.0, 2)));
    assert!(model.model_proxy_spend.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refreshing_a_topic_that_is_not_subscribed_does_nothing() {
    let _state = IsolatedState::new();
    let wakes = Arc::new(Counting::default());
    let mut feed = ViewFeed::new(
        &bare_cfg(),
        wakes.clone(),
        tokio::runtime::Handle::current(),
        None,
    );
    feed.set_wanted(Vec::new());
    feed.refresh(&TopicId::Usage);
    assert!(matches!(feed.link, Link::Idle));
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_usage_gather_reaches_the_loop_through_the_stream() {
    let _state = IsolatedState::new();
    let mut cfg = bare_cfg();
    cfg.usage.enabled = true;
    // No network, no profile discovery, no transcript scan: the isolated home
    // holds no credentials, so the gather is fast and offline.
    cfg.usage.allow_network = false;
    cfg.usage.discover_profiles = false;
    cfg.usage.token_rollups = false;
    let wakes = Arc::new(Counting::default());
    let mut feed = ViewFeed::new(&cfg, wakes.clone(), tokio::runtime::Handle::current(), None);
    let mut model = crate::chrome::FrameModel::default();
    let mut polled = false;
    for _ in 0..500 {
        if wakes.0.load(Ordering::SeqCst) > 0 {
            let applied = feed.apply_pending(&mut model);
            if applied.usage_polled {
                polled = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        polled,
        "a gather is reported even when it found no account (the alert state machine and the overlay's loading shell both wait on it)"
    );
    // Dropping the topic releases the connection, as for every widget.
    feed.set_wanted(Vec::new());
    assert!(matches!(feed.link, Link::Idle));
}
#[test]
fn a_remote_client_lists_projects_from_the_stream_alone() {
    let streamed = SidebarView {
        worktrees: vec![
            sidebar_worktree("/repo/a", "a"),
            sidebar_worktree("/repo/b", "b"),
        ],
        ..SidebarView::default()
    };
    // A local client keeps the project list its own hydration built.
    let mut local = crate::chrome::FrameModel::default();
    assert!(apply_sidebar_tree_inputs(&mut local, &streamed));
    assert!(local.sidebar_workspaces.is_empty());

    let _remote = crate::remote_mode::set_for_test();
    let mut model = crate::chrome::FrameModel::default();
    assert!(apply_sidebar_tree_inputs(&mut model, &streamed));
    assert_eq!(
        model.sidebar_workspaces,
        vec![("app".into(), "repo".into(), "repo".into(), "/repo".into())],
        "one project for its two worktrees"
    );
    assert!(
        !apply_sidebar_tree_inputs(&mut model, &streamed),
        "the same body again is no change"
    );

    // A current server sends the labels once, in the workspace table.
    let mut row = sidebar_worktree("/repo/a", "a");
    row.workspace = Some(0);
    row.workspace_name.clear();
    row.workspace_kind.clear();
    let tabled = SidebarView {
        workspaces: vec![thegn_core::view::SidebarWorkspaceView {
            repo_root: "/repo".into(),
            name: "label".into(),
            kind: "dir".into(),
        }],
        worktrees: vec![row],
        ..SidebarView::default()
    };
    assert!(apply_sidebar_tree_inputs(&mut model, &tabled));
    assert_eq!(
        model.sidebar_workspaces,
        vec![("app".into(), "label".into(), "dir".into(), "/repo".into())]
    );
}

#[test]
fn only_a_remote_client_asks_the_server_for_its_name() {
    assert!(!wanted_topics(&bare_cfg()).contains(&TopicId::Status));
    let _remote = crate::remote_mode::set_for_test();
    assert!(wanted_topics(&bare_cfg()).contains(&TopicId::Status));
}
#[test]
fn only_a_remote_tui_wants_the_service_hosts_containers() {
    assert!(!is_remote_origin(None, None));
    assert!(!is_remote_origin(Some("  "), Some("")));
    assert!(is_remote_origin(Some("build-host-1:8484"), None));
    assert!(is_remote_origin(None, Some("https://build-host-1")));

    let base = wanted_topics(&bare_cfg());
    // Locally the container ticker lists this machine, which is the service
    // host: no topic, so nothing is listed twice.
    assert!(!wanted_for(base.clone(), false).contains(&TopicId::Containers));
    let remote = wanted_for(base, true);
    assert!(remote.contains(&TopicId::Containers));
    // Idempotent: a reload that re-derives the set does not duplicate it.
    assert_eq!(wanted_for(remote.clone(), true), remote);
}

fn container_item(name: &str, status: &str, ours: bool) -> thegn_core::view::ContainerViewItem {
    thegn_core::view::ContainerViewItem {
        name: name.into(),
        image: "img:1".into(),
        status: status.into(),
        ours,
        backend: "podman".into(),
    }
}

#[test]
fn a_containers_body_replaces_the_listing_and_tracks_active_health() {
    let mut model = crate::chrome::FrameModel {
        active_container_name: "thegn-active".into(),
        ..Default::default()
    };
    let view = thegn_core::view::ContainersView {
        items: vec![
            container_item("thegn-active", "Up 2 minutes", true),
            container_item("postgres-dev", "Up 1 hour", false),
        ],
        truncated: false,
    };
    assert!(apply_containers(&mut model, &view, "default"));
    assert!(model.containers_listed);
    let names: Vec<_> = model.containers.iter().map(|c| c.name.as_str()).collect();
    // Ownership is re-stamped against this TUI's registry (no worktree
    // here, so nothing is owned) and the rows re-sorted the way the local
    // listing is.
    assert_eq!(names, ["postgres-dev", "thegn-active"]);
    assert!(model.containers.iter().all(|c| !c.ours));
    assert_eq!(
        model.container_health,
        crate::chrome::ContainerHealth::Healthy
    );
    // An identical redelivery repaints nothing.
    assert!(!apply_containers(&mut model, &view, "default"));

    let degraded = thegn_core::view::ContainersView {
        items: vec![container_item("thegn-active", "Exited (1) 3s ago", true)],
        truncated: false,
    };
    assert!(apply_containers(&mut model, &degraded, "default"));
    assert!(matches!(
        model.container_health,
        crate::chrome::ContainerHealth::Degraded(_)
    ));
    // An empty host is a listing, not "never listed".
    let empty = thegn_core::view::ContainersView::default();
    assert!(apply_containers(&mut model, &empty, "default"));
    assert!(model.containers.is_empty() && model.containers_listed);
}

// --- a stream that ends -------------------------------------------------------

/// A feed connected to a real in-process service, with a short retry interval.
async fn live_feed(model: &mut crate::chrome::FrameModel) -> ViewFeed {
    let wakes = Arc::new(Counting::default());
    let mut feed = ViewFeed::new(&bare_cfg(), wakes, tokio::runtime::Handle::current(), None);
    feed.retry_interval = Duration::from_millis(50);
    until_live(&mut feed, model).await;
    feed
}

const REVOKED_CLOSE: &str =
    "daemon closed the stream (close code 1008): pairing revoked or expired";

fn revoked() -> StreamEnded {
    StreamEnded::Protocol(REVOKED_CLOSE.into())
}

async fn until_live(feed: &mut ViewFeed, model: &mut crate::chrome::FrameModel) {
    for _ in 0..1500 {
        feed.apply_pending(model);
        if matches!(feed.link, Link::Live(_)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the feed never connected: {:?}", model.config_banner);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_end_shows_a_banner_and_retries() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel {
        config_banner: Some("config degraded".into()),
        ..Default::default()
    };
    let mut feed = live_feed(&mut model).await;
    assert_eq!(model.config_banner.as_deref(), Some("config degraded"));

    feed.on_ended(&StreamEnded::Clean);
    assert!(matches!(feed.link, Link::GaveUp));
    assert!(feed.apply_pending(&mut model).statusbar);
    // Both diagnostics are up during the outage.
    let banner = model.config_banner.clone().unwrap_or_default();
    assert!(banner.starts_with("views disconnected"), "{banner}");
    assert!(banner.ends_with(" | config degraded"), "{banner}");

    // The armed retry reconnects, and only the view part goes.
    until_live(&mut feed, &mut model).await;
    assert_eq!(model.config_banner.as_deref(), Some("config degraded"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_diagnostic_published_during_an_outage_is_shown_with_it() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel::default();
    let mut feed = live_feed(&mut model).await;

    feed.on_ended(&revoked());
    feed.apply_pending(&mut model);
    assert_eq!(model.config_banner.as_deref(), Some(VIEW_REVOKED_BANNER));

    // A reload writes its own diagnostic over the slot...
    model.config_banner = Some("CONFIG RELOAD FAILED".into());
    assert!(feed.apply_pending(&mut model).statusbar);
    assert_eq!(
        model.config_banner,
        Some(format!("{VIEW_REVOKED_BANNER} | CONFIG RELOAD FAILED"))
    );
    assert!(!feed.apply_pending(&mut model).statusbar, "nothing changed");
    // ...and a later good one clears it, leaving the view's.
    model.config_banner = None;
    assert!(feed.apply_pending(&mut model).statusbar);
    assert_eq!(model.config_banner.as_deref(), Some(VIEW_REVOKED_BANNER));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_stream_says_reconnecting_at_once() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel::default();
    let mut feed = live_feed(&mut model).await;

    feed.on_ended(&StreamEnded::TransportLost("reset".into()));
    assert!(matches!(feed.link, Link::Connecting));
    assert_eq!(feed.banner.as_deref(), Some(VIEW_RECONNECTING_BANNER));

    until_live(&mut feed, &mut model).await;
    assert_eq!(model.config_banner, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revocation_shows_its_own_message_and_is_not_retried() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel::default();
    let mut feed = live_feed(&mut model).await;

    feed.on_ended(&revoked());
    // Well past the retry interval, still waiting for the person.
    tokio::time::sleep(Duration::from_millis(300)).await;
    feed.apply_pending(&mut model);
    assert!(matches!(feed.link, Link::Revoked));
    let banner = model.config_banner.as_deref().unwrap_or_default();
    assert!(banner.starts_with("access revoked; re-pair"), "{banner}");

    // A config reload re-applies the wanted topics; none of these connects.
    let wanted = wanted_topics(&bare_cfg());
    for topics in [wanted.clone(), Vec::new(), wanted] {
        let shown = !topics.is_empty();
        feed.set_wanted(topics);
        assert!(matches!(feed.link, Link::Revoked));
        feed.apply_pending(&mut model);
        assert_eq!(
            model.config_banner.as_deref(),
            shown.then_some(VIEW_REVOKED_BANNER)
        );
    }
}

/// Regression: a refresh queued as the service closed the socket turned the
/// revocation into an ordinary, retried end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_racing_a_revocation_still_shows_it() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel::default();
    let mut feed = live_feed(&mut model).await;
    let (_frames, stream) = crate::control_handle::ended_socket_views(
        thegn_svc::control::client::StreamEnd::Protocol(REVOKED_CLOSE.into()),
        Arc::new(Counting::default()),
    );
    let Link::Live(live) = &mut feed.link else {
        panic!("the feed is live");
    };
    live.stream = stream;
    assert!(feed.subscribed.contains(&TopicId::Sidebar));
    feed.refresh(&TopicId::Sidebar);

    for _ in 0..500 {
        feed.apply_pending(&mut model);
        if feed.banner.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    feed.apply_pending(&mut model);
    assert!(matches!(feed.link, Link::Revoked));
    assert_eq!(model.config_banner.as_deref(), Some(VIEW_REVOKED_BANNER));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protocol_failure_stops_visibly_and_is_not_retried_on_the_timer() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel::default();
    let mut feed = live_feed(&mut model).await;

    feed.on_ended(&StreamEnded::Protocol("duplicate Hello".into()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    feed.apply_pending(&mut model);
    assert!(matches!(feed.link, Link::GaveUp));
    assert_eq!(model.config_banner.as_deref(), Some(VIEW_PROTOCOL_BANNER));

    // Unlike a revocation, a config reload tries again.
    feed.set_wanted(wanted_topics(&bare_cfg()));
    until_live(&mut feed, &mut model).await;
    assert_eq!(model.config_banner, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_superseded_or_unwanted_retry_never_wakes_the_loop() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel::default();
    let mut feed = live_feed(&mut model).await;
    // From here only the retry timers hold this waker.
    let wakes = Arc::new(Counting::default());
    feed.waker = wakes.clone();
    feed.retry_interval = Duration::from_millis(200);

    feed.on_ended(&StreamEnded::Clean);
    feed.on_ended(&StreamEnded::Clean);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "one retry, one wake");

    feed.on_ended(&StreamEnded::Clean);
    feed.set_wanted(Vec::new());
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "the retry was cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skew_refusal_recovers_when_the_service_offers_the_features() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel::default();
    let mut feed = live_feed(&mut model).await;

    // A connect attempt met a service without the features...
    let refusal = restart_daemon_status(&["views.v1".into()]);
    feed.link = Link::Connecting;
    feed.tx.send(Msg::Refused(refusal.clone())).unwrap();
    feed.apply_pending(&mut model);
    assert!(matches!(feed.link, Link::GaveUp));
    assert_eq!(model.config_banner.as_deref(), Some(refusal.as_str()));

    // ...and the retry meets one that has them (the real in-process service).
    until_live(&mut feed, &mut model).await;
    assert_eq!(model.config_banner, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_stream_with_nothing_wanted_leaves_no_banner() {
    let _state = IsolatedState::new();
    let mut model = crate::chrome::FrameModel::default();
    let mut feed = live_feed(&mut model).await;
    feed.on_ended(&StreamEnded::Clean);
    feed.apply_pending(&mut model);
    assert!(model.config_banner.is_some());

    feed.set_wanted(Vec::new());
    tokio::time::sleep(Duration::from_millis(300)).await;
    feed.apply_pending(&mut model);
    assert!(matches!(feed.link, Link::Idle));
    assert_eq!(model.config_banner, None);
}
