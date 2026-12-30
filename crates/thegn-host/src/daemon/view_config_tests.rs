//! A live config reload re-points the producers that read configuration: the
//! pure "which topics changed" table, the service's current-configuration cell,
//! the watcher's debounce, and one end-to-end pass in which a reload makes a
//! subscribed `metrics` topic scrape a target it did not know at start.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thegn_core::config::{Config, MetricsTarget};
use thegn_core::control_wire::EventFrame;
use thegn_core::db::Db;
use thegn_core::view::{MetricsView, TopicId};

use super::*;
use crate::daemon::in_process::InProcessSeed;
use crate::daemon::support::IsolatedState;

fn target(url: &str) -> MetricsTarget {
    MetricsTarget {
        name: "svc".into(),
        url: url.into(),
        kind: Default::default(),
        command: Vec::new(),
        metrics: vec!["requests_total".into()],
        labels: Default::default(),
    }
}

fn with_weather(location: &str) -> Config {
    let mut cfg = Config::default();
    cfg.weather.enabled = true;
    cfg.weather.location = location.into();
    cfg
}

fn service(state: &IsolatedState, config: Config) -> Arc<DaemonService> {
    DaemonService::new_in_process(InProcessSeed {
        config: Arc::new(config),
        db: Arc::new(Mutex::new(Db::open_memory().expect("in-memory db"))),
        socket: state.root().join("ctl").join("c.sock"),
        profile_root: state.root().join("profile"),
    })
}

// --- which topics a change re-points ------------------------------------------------

#[test]
fn a_change_pokes_exactly_the_topics_whose_inputs_changed() {
    // Usage is on by default; the baseline turns it off so each row below
    // changes one thing.
    let mut base = Config::default();
    base.usage.enabled = false;
    assert!(changed_topics(&base, &base).is_empty());

    let mut calendar = base.clone();
    calendar.calendar.week_start = thegn_core::config_calendar::WeekStart::Sunday;
    assert!(calendar_config_changed(&base, &calendar));
    assert!(!calendar_config_changed(&base, &base));

    // A location, provider or units change is weather and nothing else.
    assert_eq!(
        changed_topics(&with_weather("Oslo"), &with_weather("Bergen")),
        [TopicId::Weather]
    );
    let mut units = with_weather("Oslo");
    units.weather.units = thegn_core::config_weather::WeatherUnits::Imperial;
    assert_eq!(
        changed_topics(&with_weather("Oslo"), &units),
        [TopicId::Weather]
    );

    // A target, an interval or a timeout is metrics and nothing else.
    let mut added = base.clone();
    added.metrics.targets.push(target("http://127.0.0.1:1/m"));
    assert_eq!(changed_topics(&base, &added), [TopicId::Metrics]);
    let mut slower = added.clone();
    slower.metrics.interval_secs = 30.0;
    assert_eq!(changed_topics(&added, &slower), [TopicId::Metrics]);

    // Usage follows `[usage]` and the proxy's spend inputs.
    let mut usage = base.clone();
    usage.usage.enabled = true;
    assert_eq!(changed_topics(&base, &usage), [TopicId::Usage]);
    let mut proxy = base.clone();
    proxy.model_proxy.enabled = true;
    assert_eq!(changed_topics(&base, &proxy), [TopicId::Usage]);
    let mut budget = base.clone();
    budget.model_proxy.budget.enabled = true;
    assert_eq!(changed_topics(&base, &budget), [TopicId::Usage]);

    // Several at once keep a stable order; an unrelated edit pokes nothing.
    let mut both = added.clone();
    both.weather.enabled = true;
    both.usage.enabled = true;
    assert_eq!(
        changed_topics(&base, &both),
        [TopicId::Weather, TopicId::Metrics, TopicId::Usage]
    );
    let mut unrelated = base.clone();
    unrelated.ui.sidebar_width = Some(33);
    assert!(changed_topics(&base, &unrelated).is_empty());

    let mut bound = base.clone();
    bound
        .keybinds
        .normal
        .insert("toggle-sidebar".into(), "Ctrl Alt s".into());
    assert_eq!(changed_topics(&base, &bound), [TopicId::Config]);
    let mut removed = bound.clone();
    removed.keybinds.normal.clear();
    assert_eq!(changed_topics(&bound, &removed), [TopicId::Config]);
}

#[test]
fn keybind_projection_contains_only_the_flat_normal_overrides() {
    let mut config = Config::default();
    config
        .keybinds
        .normal
        .insert("toggle-sidebar".into(), "Ctrl Alt s".into());
    config
        .keybinds
        .vim_normal
        .insert("focus-down".into(), "j".into());
    assert_eq!(
        keybind_projection(&config, &[]).keybinds,
        std::collections::BTreeMap::from([("toggle-sidebar".into(), "Ctrl Alt s".into())])
    );
}

#[test]
fn profile_global_chord_winner_is_projected_and_invalidates_on_reload() {
    let profile_wins = toml::from_str::<Config>(
        "profile = \"work\"\n[profiles.work.keybinds]\ntoggle-sidebar = \"Ctrl Alt s\"\n[keybinds]\ntoggle-panel = \"Ctrl Alt s\"\n",
    )
    .unwrap();
    let global_wins = toml::from_str::<Config>(
        "profile = \"work\"\n[profiles.work.keybinds]\ntoggle-panel = \"Ctrl Alt s\"\n[keybinds]\ntoggle-sidebar = \"Ctrl Alt s\"\n",
    )
    .unwrap();
    let old = keybind_projection(&profile_wins, &[]);
    let new = keybind_projection(&global_wins, &[]);
    assert_eq!(
        old.keybinds.get("toggle-panel").map(String::as_str),
        Some("Ctrl Alt s")
    );
    assert_eq!(
        old.keybinds.get("toggle-sidebar").map(String::as_str),
        Some("none")
    );
    assert_eq!(
        new.keybinds.get("toggle-sidebar").map(String::as_str),
        Some("Ctrl Alt s")
    );
    assert_eq!(
        new.keybinds.get("toggle-panel").map(String::as_str),
        Some("none")
    );
    assert_ne!(old, new);
    assert_eq!(
        changed_topics(&profile_wins, &global_wins),
        [TopicId::Config]
    );
}

#[test]
fn equivalent_chord_layer_order_is_retained_even_when_flat_projection_matches() {
    let profile_wins = toml::from_str::<Config>(
        "profile = \"work\"\n[profiles.work.keybinds]\ntoggle-sidebar = \"Control Alt F9\"\n[keybinds]\ntoggle-panel = \"Ctrl Alt F9\"\n",
    ).unwrap();
    let global_wins = toml::from_str::<Config>(
        "profile = \"work\"\n[profiles.work.keybinds]\ntoggle-panel = \"Ctrl Alt F9\"\n[keybinds]\ntoggle-sidebar = \"Control Alt F9\"\n",
    ).unwrap();
    let profile = keybind_projection(&profile_wins, &[]);
    let global = keybind_projection(&global_wins, &[]);
    assert_eq!(profile.keybinds, global.keybinds);
    assert_ne!(profile.keybind_layers, global.keybind_layers);
    assert_eq!(
        changed_topics(&profile_wins, &global_wins),
        [TopicId::Config]
    );
}

#[test]
fn worktree_projection_includes_workspace_and_repository_layers_in_order() {
    let dir = tempfile::tempdir().expect("repo root");
    std::fs::write(
        dir.path().join(".thegn.toml"),
        "[keybinds]\nfocus-down = \"Alt r\"\n",
    )
    .expect("repo overlay");
    let config = toml::from_str::<Config>(
        "profile = \"work\"\n[profiles.work.keybinds]\nfocus-down = \"Alt p\"\n[keybinds]\nfocus-down = \"Alt g\"\n[workspace.repo.keybinds]\nfocus-down = \"Alt w\"\n",
    )
    .expect("config");
    assert_eq!(
        changed_topics(&Config::default(), &config),
        [TopicId::Config]
    );
    let projection = keybind_projection(
        &config,
        &[("wt-id".into(), dir.path().to_path_buf(), "repo".into())],
    );
    let layers = projection.worktree_keybind_layers.get("wt-id").unwrap();
    assert_eq!(layers.len(), 4);
    assert_eq!(
        layers[0].get("focus-down").map(String::as_str),
        Some("Alt p")
    );
    assert_eq!(
        layers[1].get("focus-down").map(String::as_str),
        Some("Alt g")
    );
    assert_eq!(
        layers[2].get("focus-down").map(String::as_str),
        Some("Alt w")
    );
    assert_eq!(
        layers[3].get("focus-down").map(String::as_str),
        Some("Alt r")
    );
}

// --- the theme and ui sections ------------------------------------------------------

/// Every scalar key a client follows: its table, a non-default assignment, and
/// where the projection carries it. The color keys have their own test.
const CLIENT_KEYS: &[[&str; 3]] = &[
    ["theme", "preset = 'nord'", "/theme/preset"],
    ["theme", "accent = '#010203'", "/theme/tokens/accent"],
    ["theme", "focus_border = '#010203'", "/theme/tokens/focus"],
    ["theme", "pane_padding = 2", "/ui/density/pane_padding"],
    ["theme", "mascot_motion = 'still'", "/ui/motion/mascot"],
    [
        "clipboard",
        "copy_on_select = false",
        "/ui/input/copy_on_select",
    ],
    [
        "clipboard",
        "allow_pane_writes = true",
        "/ui/input/allow_pane_writes",
    ],
    [
        "clipboard",
        "word_separators = ' /'",
        "/ui/input/word_separators",
    ],
    ["stats.alerts", "toast = true", "/ui/toast/stats_alerts"],
    [
        "palette",
        "content_max_results = 7",
        "/ui/palette/content_max_results",
    ],
    [
        "palette",
        "file_max_results = 7",
        "/ui/palette/file_max_results",
    ],
    [
        "palette",
        "symbol_max_results = 7",
        "/ui/palette/symbol_max_results",
    ],
    [
        "palette",
        "content_search_hidden = true",
        "/ui/palette/content_search_hidden",
    ],
    [
        "palette",
        "atuin_history = true",
        "/ui/palette/atuin_history",
    ],
];

fn projection_json(config: &Config) -> serde_json::Value {
    serde_json::to_value(config_projection(config, &[], &[], 1)).unwrap()
}

#[test]
fn every_client_relevant_key_appears_in_the_projection() {
    let base = Config::default();
    let before = projection_json(&base);
    for [table, assignment, pointer] in CLIENT_KEYS {
        let edited = toml::from_str::<Config>(&format!("[{table}]\n{assignment}\n")).unwrap();
        let old = before.pointer(pointer);
        assert!(old.is_some(), "{pointer} is not projected");
        assert_ne!(
            old,
            projection_json(&edited).pointer(pointer),
            "[{table}] {assignment}"
        );
        assert_eq!(
            changed_topics(&base, &edited),
            [TopicId::Config],
            "[{table}] {assignment}"
        );
    }
}

#[test]
fn every_theme_color_and_hue_key_appears_as_a_token() {
    use thegn_core::config::{ThemeColors, ThemeHues};
    let set = || Some("#010203".to_owned());
    // Spelled out, so a new key does not compile until it is listed.
    let colors = ThemeColors {
        bg0: set(),
        bg1: set(),
        panel: set(),
        panel_alt: set(),
        panel2: set(),
        raise: set(),
        border: set(),
        text: set(),
        dim: set(),
        faint: set(),
        ghost: set(),
        ghost2: set(),
        ghost3: set(),
        shadow_bg: set(),
        shadow_fg: set(),
        chip_fg: set(),
        activity_active: set(),
        activity_waiting: set(),
        activity_done: set(),
    };
    let hues = ThemeHues {
        teal: set(),
        magenta: set(),
        purple: set(),
        green: set(),
        amber: set(),
        red: set(),
        blue: set(),
        orange: set(),
    };
    for (table, keys) in [
        ("colors", serde_json::to_value(&colors).unwrap()),
        ("hues", serde_json::to_value(&hues).unwrap()),
    ] {
        for key in keys.as_object().unwrap().keys() {
            let text = format!("[theme.{table}]\n{key} = '#010203'\n");
            let edited = toml::from_str::<Config>(&text).unwrap();
            let theme = config_projection(&edited, &[], &[], 1).theme;
            assert_eq!(
                theme.tokens.get(key).map(String::as_str),
                Some("1;2;3"),
                "{text}"
            );
            assert_eq!(
                changed_topics(&Config::default(), &edited),
                [TopicId::Config],
                "{text}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_theme_edit_reaches_a_config_subscriber_with_a_new_generation() {
    let state = IsolatedState::new();
    let svc = service(&state, Config::default());
    let mut sub = svc.views.connect();
    sub.control.subscribe(&[TopicId::Config]);
    let first = next_config(&mut sub).await;
    assert_eq!(first.generation, 1);
    assert_eq!(first.theme.preset, "prism");

    // A reload that changes nothing here keeps the generation.
    apply(&svc, Arc::new(with_weather("Oslo")));
    let mut themed = with_weather("Oslo");
    themed.theme.preset = "nord".into();
    themed.theme.colors.bg0 = Some("#010203".into());
    let palette = themed.palette();
    assert_eq!(apply(&svc, Arc::new(themed)), [TopicId::Config]);
    let second = next_config(&mut sub).await;
    assert_eq!(second.generation, 2);
    assert_eq!(second.theme.preset, "nord");
    assert_eq!(second.theme.tokens["bg0"], "1;2;3");
    assert_eq!(second.theme.palette(), Some(palette));
}

#[tokio::test]
async fn a_selected_user_theme_is_resolved_from_its_file() {
    let _state = IsolatedState::new();
    let palette = thegn_core::theme::Palette {
        bg0: "1;2;3".into(),
        ..Default::default()
    };
    let user = UserTheme::from_palette("paperback", &palette);
    let dir = thegn_core::util::thegn_config_dir().join("themes");
    let mut config = Config::default();
    config.theme.preset = "paperback".into();
    assert!(user_themes(&config).await.is_empty());
    assert!(!dir.exists(), "building a view creates no directory");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("paperback.toml"), user.to_toml().unwrap()).unwrap();
    config.theme.preset = Config::default().theme.preset;
    assert!(
        user_themes(&config).await.is_empty(),
        "a built-in preset reads no file"
    );
    // The config stores a user theme's ID; its name selects it too.
    for selection in [user.id().to_string(), "paperback".to_owned()] {
        config.theme.preset = selection;
        let users = user_themes(&config).await;
        let theme = config_projection(&config, &[], &users, 1).theme;
        assert_eq!(theme.preset, "paperback");
        assert_eq!(theme.tokens["bg0"], "1;2;3");
    }
}

// --- the current-configuration cell -------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_is_the_snapshot_until_a_reload_is_applied() {
    let state = IsolatedState::new();
    let svc = service(&state, with_weather("Oslo"));
    assert_eq!(current(&svc).weather.location, "Oslo", "the boot snapshot");

    let poked = apply(&svc, Arc::new(with_weather("Bergen")));
    assert_eq!(poked, [TopicId::Weather]);
    assert_eq!(
        current(&svc).weather.location,
        "Bergen",
        "producers read the reloaded configuration"
    );
    // The service's own snapshot is untouched: it is what a restart starts from.
    assert_eq!(svc.config.weather.location, "Oslo");

    // Re-applying the same configuration changes nothing, so it pokes nothing.
    assert!(apply(&svc, Arc::new(with_weather("Bergen"))).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_services_in_one_process_keep_separate_configurations() {
    let state = IsolatedState::new();
    let one = service(&state, with_weather("Oslo"));
    let two = service(&state, with_weather("Oslo"));
    apply(&one, Arc::new(with_weather("Bergen")));
    assert_eq!(current(&one).weather.location, "Bergen");
    assert_eq!(current(&two).weather.location, "Oslo");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_watches_until_a_topic_is_subscribed() {
    let state = IsolatedState::new();
    let svc = service(&state, Config::default());
    // Building a service and applying a reload start no watcher.
    apply(&svc, Arc::new(with_weather("Oslo")));
    assert!(!is_watching(&svc.daemon_id), "no subscriber, no watcher");

    // The first config subscription starts exactly one watcher.
    let sub = svc.views.connect();
    sub.control.subscribe(&[TopicId::Config]);
    wait_until(|| is_watching(&svc.daemon_id)).await;
    ensure_watching(&svc);
    assert!(is_watching(&svc.daemon_id));

    // A topic that reads no configuration never starts one.
    let other = service(&state, Config::default());
    let sub = other.views.connect();
    sub.control.subscribe(&[TopicId::Status]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!is_watching(&other.daemon_id));
}

async fn wait_until(mut done: impl FnMut() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not reached in 5 s");
}

// --- the watcher ----------------------------------------------------------------------

#[test]
fn a_burst_of_file_events_is_one_reload() {
    let dir = tempfile::tempdir().expect("temp dir");
    let reloads = Arc::new(AtomicUsize::new(0));
    let path = dir.path().to_path_buf();
    let counter = reloads.clone();
    let thread = std::thread::spawn(move || {
        watch_dir(&path, || {
            // Ends the loop after the first settled burst.
            counter.fetch_add(1, Ordering::SeqCst);
            false
        });
    });
    // Let the watcher register before writing.
    std::thread::sleep(Duration::from_millis(300));
    let file = dir.path().join("config.toml");
    for n in 0..5 {
        std::fs::write(&file, format!("[weather]\nenabled = {}\n", n % 2 == 0)).expect("write");
        std::thread::sleep(Duration::from_millis(20));
    }
    thread.join().expect("the watch loop ended");
    assert_eq!(
        reloads.load(Ordering::SeqCst),
        1,
        "five saves inside the debounce window reload once"
    );
}

#[test]
fn a_dropped_service_ends_the_watcher() {
    let weak = {
        let state = IsolatedState::new();
        let svc = service(&state, Config::default());
        Arc::downgrade(&svc)
    };
    assert!(
        !reload_into(&weak, || panic!("a gone service must not reload")),
        "the watcher is told to stop"
    );
}

// --- a reload re-points a subscribed producer ------------------------------------------

/// A loopback endpoint answering every request with one Prometheus sample.
async fn metrics_endpoint(value: u32) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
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
            let body = format!("requests_total {value}\n");
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            if socket.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
        }
    });
    addr
}

/// The next metrics body a subscription delivers, decoded.
async fn next_metrics(sub: &mut thegn_svc::control::ViewSubscription) -> MetricsView {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), sub.frames.recv())
            .await
            .expect("a frame within 10 s")
            .expect("the stream is open");
        let body = match frame {
            EventFrame::ViewSnapshot { body, .. } | EventFrame::ViewDelta { body, .. } => body,
            _ => continue,
        };
        return serde_json::from_str(&body).expect("a metrics body");
    }
}

async fn next_config(
    sub: &mut thegn_svc::control::ViewSubscription,
) -> thegn_core::view::ConfigView {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), sub.frames.recv())
            .await
            .expect("a frame within 10 s")
            .expect("the stream is open");
        let body = match frame {
            EventFrame::ViewSnapshot { topic, body, .. }
            | EventFrame::ViewDelta { topic, body, .. }
                if TopicId::parse(&topic) == TopicId::Config =>
            {
                body
            }
            _ => continue,
        };
        return serde_json::from_str(&body).expect("a config body");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_topic_delivers_initial_projection_and_full_reload_values() {
    let state = IsolatedState::new();
    let svc = service(&state, Config::default());
    let mut sub = svc.views.connect();
    sub.control.subscribe(&[TopicId::Config]);
    assert!(next_config(&mut sub).await.keybinds.is_empty());

    let mut overridden = Config::default();
    overridden
        .keybinds
        .normal
        .insert("toggle-sidebar".into(), "Ctrl Alt s".into());
    assert_eq!(apply(&svc, Arc::new(overridden)), [TopicId::Config]);
    assert_eq!(
        next_config(&mut sub)
            .await
            .keybinds
            .get("toggle-sidebar")
            .map(String::as_str),
        Some("Ctrl Alt s")
    );

    assert_eq!(apply(&svc, Arc::new(Config::default())), [TopicId::Config]);
    assert!(next_config(&mut sub).await.keybinds.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_topic_reload_carries_a_changed_profile_global_winner() {
    let state = IsolatedState::new();
    let first = toml::from_str::<Config>(
        "profile = \"work\"\n[profiles.work.keybinds]\ntoggle-sidebar = \"Ctrl Alt s\"\n[keybinds]\ntoggle-panel = \"Ctrl Alt s\"\n",
    )
    .unwrap();
    let svc = service(&state, first.clone());
    let mut sub = svc.views.connect();
    sub.control.subscribe(&[TopicId::Config]);
    let initial = next_config(&mut sub).await;
    assert_eq!(
        initial.keybinds.get("toggle-panel").map(String::as_str),
        Some("Ctrl Alt s")
    );
    assert_eq!(
        initial.keybinds.get("toggle-sidebar").map(String::as_str),
        Some("none")
    );

    let second = toml::from_str::<Config>(
        "profile = \"work\"\n[profiles.work.keybinds]\ntoggle-panel = \"Ctrl Alt s\"\n[keybinds]\ntoggle-sidebar = \"Ctrl Alt s\"\n",
    )
    .unwrap();
    assert_eq!(apply(&svc, Arc::new(second)), [TopicId::Config]);
    let updated = next_config(&mut sub).await;
    assert_eq!(
        updated.keybinds.get("toggle-sidebar").map(String::as_str),
        Some("Ctrl Alt s")
    );
    assert_eq!(
        updated.keybinds.get("toggle-panel").map(String::as_str),
        Some("none")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_re_points_a_subscribed_metrics_topic() {
    let state = IsolatedState::new();
    // The service starts with no scrape target at all.
    let svc = service(&state, Config::default());
    let mut sub = svc.views.connect();
    sub.control.subscribe(&[TopicId::Metrics]);
    assert!(
        next_metrics(&mut sub).await.targets.is_empty(),
        "nothing is configured at start"
    );

    // The user adds a target and saves: the watcher's job is to call `apply`
    // with the re-admitted configuration, which is exactly this.
    let addr = metrics_endpoint(42).await;
    let mut reloaded = Config::default();
    reloaded
        .metrics
        .targets
        .push(target(&format!("http://{addr}/metrics")));
    assert_eq!(apply(&svc, Arc::new(reloaded)), [TopicId::Metrics]);

    let body = next_metrics(&mut sub).await;
    assert_eq!(body.targets.len(), 1, "the new target is scraped");
    assert_eq!(body.targets[0].samples[0].value, 42.0);

    // A second reload that removes it empties the topic again.
    assert_eq!(apply(&svc, Arc::new(Config::default())), [TopicId::Metrics]);
    assert!(next_metrics(&mut sub).await.targets.is_empty());
}

// --- the daemon schedulers (THE-4109) ---------------------------------------------

#[test]
fn scheduler_changes_flags_merge_queue_and_automations() {
    let base = Config::default();
    assert_eq!(scheduler_changes(&base, &base), SchedulerChanges::default());

    let mut merge = base.clone();
    merge.merge_queue.on_landed = thegn_core::config::OnLanded::Off;
    assert_eq!(
        scheduler_changes(&base, &merge),
        SchedulerChanges {
            any: true,
            automations: false,
        }
    );

    let mut rules = base.clone();
    rules
        .automations
        .rules
        .push(thegn_core::config_automations::AutomationRuleConfig::default());
    let changes = scheduler_changes(&base, &rules);
    assert!(changes.any && changes.automations);
}

#[test]
fn only_follow_schedulers_marks_a_service() {
    let state = IsolatedState::new();
    let svc = service(&state, Config::default());
    assert!(
        !follows_schedulers(&svc),
        "the UI-hosted service never follows"
    );
    follow_schedulers(&svc);
    assert!(follows_schedulers(&svc));
    assert!(is_watching(&svc.daemon_id));
}
