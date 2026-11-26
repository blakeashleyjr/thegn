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
use crate::testenv::IsolatedState;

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

    // The first subscription to a config-driven topic starts exactly one.
    let sub = svc.views.connect();
    sub.control.subscribe(&[TopicId::Metrics]);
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
