use super::*;
use axum::serve::Listener;
use std::fmt::Write as _;
use thegn_core::config_calendar::{CalendarAccount, CalendarConfig, CalendarProviderKind};

struct CountingListener {
    inner: tokio::net::TcpListener,
    accepts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl axum::serve::Listener for CountingListener {
    type Io = tokio::net::TcpStream;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, address)) => {
                    self.accepts
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return (stream, address);
                }
                Err(_) => tokio::task::yield_now().await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A default budget over a private pool, so parallel tests never contend for
/// the process-wide one.
fn adm() -> AccountAdmission {
    AccountAdmission::isolated(AdmissionBudget::default(), thegn_core::calendar::Tz::UTC)
}

/// A router over a private pool.
fn router(cfg: &CalendarConfig) -> CalendarRouter {
    CalendarRouter::from_config_with_pool(
        cfg,
        AdmissionPool::new(
            thegn_core::calendar::admission::GLOBAL_MAX_RECORDS,
            thegn_core::calendar::admission::GLOBAL_MAX_BYTES,
        ),
    )
}

fn account(name: &str, provider: CalendarProviderKind) -> CalendarAccount {
    CalendarAccount {
        name: name.into(),
        provider,
        ..Default::default()
    }
}

#[derive(Default)]
struct ActiveFetches {
    active: std::sync::atomic::AtomicUsize,
    max: std::sync::atomic::AtomicUsize,
}

impl ActiveFetches {
    fn enter(&self) {
        let active = self
            .active
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.max
            .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
    }

    fn leave(&self) {
        self.active
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

struct TimedFake {
    provider: &'static str,
    delay: std::time::Duration,
    fail: bool,
    active: std::sync::Arc<ActiveFetches>,
}

impl CalendarBackend for TimedFake {
    fn provider_id(&self) -> &'static str {
        self.provider
    }

    fn caps(&self) -> CalendarCaps {
        CalendarCaps::default()
    }

    fn list_events<'a>(
        &'a self,
        _from: chrono::NaiveDate,
        _to: chrono::NaiveDate,
        _sync_token: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<EventPage, CalendarError>> {
        Box::pin(async move {
            self.active.enter();
            tokio::time::sleep(self.delay).await;
            self.active.leave();
            if self.fail {
                Err(CalendarError::Network("timed out".into()))
            } else {
                EventPage::try_new(PageMode::Snapshot, vec![], vec![], "", &adm())
            }
        })
    }
}

fn timed_fake(
    provider: &'static str,
    delay: std::time::Duration,
    fail: bool,
    active: std::sync::Arc<ActiveFetches>,
) -> Box<dyn CalendarBackend> {
    Box::new(TimedFake {
        provider,
        delay,
        fail,
        active,
    })
}

const ONE_EVENT: &str = "\
BEGIN:VCALENDAR
BEGIN:VEVENT
UID:e1
SUMMARY:Standup
DTSTART;TZID=UTC:20260821T093000
DTEND;TZID=UTC:20260821T094500
END:VEVENT
END:VCALENDAR";

#[derive(Default)]
struct MutationCalls {
    list: std::sync::atomic::AtomicUsize,
    create: std::sync::atomic::AtomicUsize,
    update: std::sync::atomic::AtomicUsize,
    delete: std::sync::atomic::AtomicUsize,
}

struct MutationSpy {
    caps: CalendarCaps,
    calls: std::sync::Arc<MutationCalls>,
    writes_supported: bool,
    provider: &'static str,
}

impl MutationSpy {
    fn new(
        caps: CalendarCaps,
        writes_supported: bool,
        provider: &'static str,
    ) -> (Self, std::sync::Arc<MutationCalls>) {
        let calls = std::sync::Arc::new(MutationCalls::default());
        (
            MutationSpy {
                caps,
                calls: calls.clone(),
                writes_supported,
                provider,
            },
            calls,
        )
    }

    fn unsupported(operation: &'static str) -> CalendarError {
        CalendarError::Unsupported(operation)
    }
}

impl CalendarBackend for MutationSpy {
    fn provider_id(&self) -> &'static str {
        self.provider
    }

    fn caps(&self) -> CalendarCaps {
        self.caps
    }

    fn list_events<'a>(
        &'a self,
        _from: chrono::NaiveDate,
        _to: chrono::NaiveDate,
        _sync_token: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<EventPage, CalendarError>> {
        self.calls
            .list
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { EventPage::try_new(PageMode::Snapshot, vec![], vec![], "", &adm()) })
    }

    fn create_event<'a>(
        &'a self,
        event: &'a thegn_core::calendar::CalEvent,
    ) -> futures_util::future::BoxFuture<'a, Result<thegn_core::calendar::CalEvent, CalendarError>>
    {
        self.calls
            .create
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if !self.writes_supported {
            return Box::pin(async { Err(Self::unsupported("creating events")) });
        }
        Box::pin(async move { Ok(event.clone()) })
    }

    fn update_event<'a>(
        &'a self,
        _id: &'a str,
        event: &'a thegn_core::calendar::CalEvent,
        _scope: EditScope,
    ) -> futures_util::future::BoxFuture<'a, Result<thegn_core::calendar::CalEvent, CalendarError>>
    {
        self.calls
            .update
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if !self.writes_supported {
            return Box::pin(async { Err(Self::unsupported("editing events")) });
        }
        Box::pin(async move { Ok(event.clone()) })
    }

    fn delete_event<'a>(
        &'a self,
        _id: &'a str,
        _scope: EditScope,
    ) -> futures_util::future::BoxFuture<'a, Result<(), CalendarError>> {
        self.calls
            .delete
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if !self.writes_supported {
            return Box::pin(async { Err(Self::unsupported("deleting events")) });
        }
        Box::pin(async { Ok(()) })
    }
}

fn mutation_event() -> thegn_core::calendar::CalEvent {
    thegn_core::calendar::CalEvent::new(
        "mutation",
        "Mutation",
        thegn_core::calendar::EventTime::Date {
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 21).unwrap(),
        },
        thegn_core::calendar::EventTime::Date {
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 22).unwrap(),
        },
    )
}

fn all_write_caps() -> CalendarCaps {
    CalendarCaps {
        create: true,
        update: true,
        delete: true,
    }
}

/// A temp dir that cleans up after itself.
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!(
            "thegn-cal-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0); // best-effort: test tmp cleanup
    }
}

/// An ICS backend reading `path` (a file or a vdir).
fn ics_backend(path: &str) -> ics::IcsBackend {
    ics::IcsBackend::new(
        &CalendarAccount {
            path: path.into(),
            ..account("t", CalendarProviderKind::Ics)
        },
        adm(),
    )
}

/// The window every test queries.
fn window() -> (chrono::NaiveDate, chrono::NaiveDate) {
    (
        chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
        chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap(),
    )
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

// --- error classification ---------------------------------------------------

#[test]
fn only_network_failures_are_transient() {
    // Load-bearing: a MISSING .ics file is a configuration mistake. Calling it
    // transient would both hide the error and wrongly mark thegn as offline.
    assert!(CalendarError::Network("timeout".into()).is_transient());
    assert!(!CalendarError::Io("no such path".into()).is_transient());
    assert!(!CalendarError::Auth("401".into()).is_transient());
    assert!(!CalendarError::Parse("bad".into()).is_transient());
    assert!(!CalendarError::NotConfigured.is_transient());
    assert!(!CalendarError::Policy("calendar destination refused").is_transient());
    assert!(!CalendarError::Unsupported("create").is_transient());
}

#[test]
fn dns_policy_and_network_failures_keep_distinct_calendar_classifications() {
    assert!(matches!(
        ics_url::map_transport_error(crate::http::CalendarHttpError::DestinationRefused),
        CalendarError::Policy("calendar destination refused")
    ));
    assert!(matches!(
        caldav::map_transport_error(crate::http::CalendarHttpError::DestinationRefused),
        CalendarError::Policy("calendar destination refused")
    ));
    let network = ics_url::map_transport_error(crate::http::CalendarHttpError::Network);
    assert!(matches!(network, CalendarError::Network(_)));
    assert!(network.is_transient());
}

#[test]
fn errors_render_readably() {
    assert!(
        CalendarError::Unsupported("creating events")
            .to_string()
            .contains("not supported")
    );
    assert!(
        CalendarError::Auth("401".into())
            .to_string()
            .contains("401")
    );
}

#[test]
fn read_only_policy_clamps_contradictory_provider_caps_and_denies_all_mutations() {
    let account = CalendarAccount {
        name: "private".into(),
        read_only: true,
        ..account("private", CalendarProviderKind::Command)
    };
    let (provider, calls) = MutationSpy::new(all_write_caps(), true, "plugin-spy");
    let backend = AccountPolicyBackend::new(&account, Box::new(provider));

    assert_eq!(
        backend.caps(),
        CalendarCaps {
            create: false,
            update: false,
            delete: false,
        }
    );
    let event = mutation_event();
    assert!(matches!(
        block_on(backend.create_event(&event)),
        Err(CalendarError::ReadOnly(CalendarMutation::Create))
    ));
    assert!(matches!(
        block_on(backend.update_event("mutation", &event, EditScope::AllInstances)),
        Err(CalendarError::ReadOnly(CalendarMutation::Update))
    ));
    assert!(matches!(
        block_on(backend.delete_event("mutation", EditScope::AllInstances)),
        Err(CalendarError::ReadOnly(CalendarMutation::Delete))
    ));
    assert_eq!(calls.create.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(calls.update.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(calls.delete.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn writable_policy_preserves_provider_caps_and_delegates_all_mutations() {
    let account = CalendarAccount {
        name: "editable".into(),
        read_only: false,
        ..account("editable", CalendarProviderKind::Command)
    };
    let (provider, calls) = MutationSpy::new(all_write_caps(), true, "writable-spy");
    let backend = AccountPolicyBackend::new(&account, Box::new(provider));
    assert_eq!(backend.caps(), all_write_caps());

    let event = mutation_event();
    assert!(block_on(backend.create_event(&event)).is_ok());
    assert!(block_on(backend.update_event("mutation", &event, EditScope::ThisInstance)).is_ok());
    assert!(block_on(backend.delete_event("mutation", EditScope::ThisInstance)).is_ok());
    assert_eq!(calls.create.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(calls.update.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(calls.delete.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn writable_policy_keeps_provider_unsupported_distinct_from_read_only() {
    let account = CalendarAccount {
        name: "unsupported".into(),
        read_only: false,
        ..account("unsupported", CalendarProviderKind::Command)
    };
    let (provider, calls) = MutationSpy::new(CalendarCaps::default(), false, "read-spy");
    let backend = AccountPolicyBackend::new(&account, Box::new(provider));
    let event = mutation_event();

    assert!(matches!(
        block_on(backend.create_event(&event)),
        Err(CalendarError::Unsupported("creating events"))
    ));
    assert!(matches!(
        block_on(backend.update_event("mutation", &event, EditScope::AllInstances)),
        Err(CalendarError::Unsupported("editing events"))
    ));
    assert!(matches!(
        block_on(backend.delete_event("mutation", EditScope::AllInstances)),
        Err(CalendarError::Unsupported("deleting events"))
    ));
    assert_eq!(calls.create.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(calls.update.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(calls.delete.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn read_only_policy_does_not_block_event_fetches() {
    let account = CalendarAccount {
        name: "readable".into(),
        read_only: true,
        ..account("readable", CalendarProviderKind::Command)
    };
    let (provider, calls) = MutationSpy::new(CalendarCaps::default(), false, "read-spy");
    let backend = AccountPolicyBackend::new(&account, Box::new(provider));
    let (from, to) = window();
    assert!(block_on(backend.list_events(from, to, "")).is_ok());
    assert_eq!(calls.list.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(calls.create.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn router_policy_blocks_command_plugin_before_provider_invocation() {
    let marker = Tmp::new("policy-plugin").0.join("invoked");
    let cfg = CalendarConfig {
        accounts: vec![CalendarAccount {
            name: "plugin".into(),
            provider: CalendarProviderKind::Command,
            read_only: true,
            command: vec![
                "sh".into(),
                "-c".into(),
                format!("touch {}", marker.display()),
            ],
            ..Default::default()
        }],
        ..CalendarConfig::default()
    };
    // Not `let router = …`: that shadows the `router()` helper for the rest of
    // the function, and later cases in this test still need to build one.
    let read_only_router = router(&cfg);
    assert!(!read_only_router.caps("plugin").unwrap().create);
    let event = mutation_event();
    assert!(matches!(
        block_on(read_only_router.create_event("plugin", &event)),
        Err(CalendarError::ReadOnly(CalendarMutation::Create))
    ));
    assert!(matches!(
        block_on(read_only_router.update_event(
            "plugin",
            "mutation",
            &event,
            EditScope::AllInstances
        )),
        Err(CalendarError::ReadOnly(CalendarMutation::Update))
    ));
    assert!(matches!(
        block_on(read_only_router.delete_event("plugin", "mutation", EditScope::AllInstances)),
        Err(CalendarError::ReadOnly(CalendarMutation::Delete))
    ));
    assert!(
        !marker.exists(),
        "the plugin must not run before policy denial"
    );

    let mut writable_cfg = cfg.clone();
    writable_cfg.accounts[0].read_only = false;
    let writable_router = router(&writable_cfg);
    assert!(!writable_router.caps("plugin").unwrap().create);
    assert!(matches!(
        block_on(writable_router.create_event("plugin", &event)),
        Err(CalendarError::Unsupported("creating events"))
    ));
    assert!(matches!(
        block_on(writable_router.update_event(
            "plugin",
            "mutation",
            &event,
            EditScope::AllInstances
        )),
        Err(CalendarError::Unsupported("editing events"))
    ));
    assert!(matches!(
        block_on(writable_router.delete_event("plugin", "mutation", EditScope::AllInstances)),
        Err(CalendarError::Unsupported("deleting events"))
    ));
    assert!(matches!(
        read_only_router.caps("missing"),
        Err(CalendarError::NotConfigured)
    ));

    let duplicate = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                name: "plugin".into(),
                provider: CalendarProviderKind::Command,
                ..Default::default()
            },
            CalendarAccount {
                name: "plugin".into(),
                provider: CalendarProviderKind::Command,
                ..Default::default()
            },
        ],
        ..CalendarConfig::default()
    };
    assert!(matches!(
        router(&duplicate).caps("plugin"),
        Err(CalendarError::NotConfigured)
    ));
}

#[test]
fn read_only_denials_emit_bounded_calendar_diagnostics() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::span;
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<BTreeMap<String, String>>>>);
    struct Fields(BTreeMap<String, String>);
    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name().to_string(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
    }
    impl Subscriber for Captured {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "thegn::calendar"
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut fields = Fields(BTreeMap::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }

    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(captured.clone());
    let account = CalendarAccount {
        name: "safe-account".into(),
        url: "https://secret.example/?token=url-secret".into(),
        token: "token-secret".into(),
        command: vec!["secret-command".into()],
        read_only: true,
        ..account("safe-account", CalendarProviderKind::Command)
    };
    let (provider, _) = MutationSpy::new(all_write_caps(), true, "plugin-spy");
    let backend = AccountPolicyBackend::new(&account, Box::new(provider));
    let event = mutation_event();
    let _ = block_on(backend.create_event(&event));
    let _ = block_on(backend.update_event("mutation", &event, EditScope::AllInstances));
    let _ = block_on(backend.delete_event("mutation", EditScope::AllInstances));

    let records = captured.0.lock().unwrap().clone();
    assert_eq!(records.len(), 3);
    for record in records {
        assert_eq!(
            record.get("account").map(String::as_str),
            Some("safe-account")
        );
        assert_eq!(
            record.get("provider").map(String::as_str),
            Some("plugin-spy")
        );
        assert!(record.contains_key("operation"));
        let rendered = format!("{record:?}");
        assert!(!rendered.contains("url-secret"));
        assert!(!rendered.contains("token-secret"));
        assert!(!rendered.contains("secret-command"));
        assert!(!rendered.contains("Mutation"));
    }
}

#[tokio::test]
async fn every_redirect_status_is_refused_without_following_or_replaying_auth() {
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let source_hits = Arc::new(AtomicUsize::new(0));
    let target_hits = Arc::new(AtomicUsize::new(0));
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let source = Arc::clone(&source_hits);
    let target = Arc::clone(&target_hits);
    let auth = Arc::clone(&auth_hits);
    let absolute_target = format!("http://{address}/target?token=redirect-secret");
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(any(move |request: Request| {
                let source = Arc::clone(&source);
                let target = Arc::clone(&target);
                let auth = Arc::clone(&auth);
                async move {
                    if request.uri().path() == "/target" {
                        target.fetch_add(1, Ordering::SeqCst);
                        return (StatusCode::OK, "must not be reached").into_response();
                    }
                    source.fetch_add(1, Ordering::SeqCst);
                    if request.headers().get("authorization")
                        == Some(&HeaderValue::from_static("Bearer feed-secret"))
                    {
                        auth.fetch_add(1, Ordering::SeqCst);
                    }
                    let status = request
                        .uri()
                        .path()
                        .trim_start_matches('/')
                        .parse::<u16>()
                        .unwrap();
                    let location = if status % 2 == 0 {
                        absolute_target.clone()
                    } else {
                        "/target?token=redirect-secret".to_owned()
                    };
                    let mut response =
                        (StatusCode::from_u16(status).unwrap(), Body::empty()).into_response();
                    response
                        .headers_mut()
                        .insert("location", HeaderValue::from_str(&location).unwrap());
                    response
                }
            })),
        )
        .await
        .unwrap();
    });

    let mut last_error = None;
    for status in [301, 302, 303, 307, 308] {
        let backend = ics_url::IcsUrlBackend::new(
            &CalendarAccount {
                url: format!("http://{address}/{status}"),
                token: "feed-secret".into(),
                allow_private_network: true,
                ..account("remote", CalendarProviderKind::IcsUrl)
            },
            adm(),
        );
        let error = backend
            .list_events(
                window().0,
                window().1,
                &ics_url::stored_cursor("UTC", "sync-secret"),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            CalendarError::Policy("calendar redirect refused")
        ));
        last_error = Some(error);
    }
    assert_eq!(source_hits.load(Ordering::SeqCst), 5);
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    assert_eq!(auth_hits.load(Ordering::SeqCst), 5);
    assert!(!last_error.unwrap().to_string().contains("redirect-secret"));
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn ics_url_304_releases_body_reservation_before_retaining_cursor() {
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::any;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(any(|| async { StatusCode::NOT_MODIFIED })),
        )
        .await
        .unwrap();
    });

    let pool = AdmissionPool::new(
        thegn_core::calendar::admission::GLOBAL_MAX_RECORDS,
        crate::http::MAX_BODY_BYTES,
    );
    let admission = AccountAdmission::new(
        AdmissionBudget::default(),
        pool.clone(),
        thegn_core::calendar::Tz::UTC,
    );
    let backend = ics_url::IcsUrlBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/calendar"),
            allow_private_network: true,
            ..account("remote", CalendarProviderKind::IcsUrl)
        },
        admission,
    );
    let cursor = ics_url::stored_cursor("UTC", "sync-secret");
    let page = backend
        .list_events(window().0, window().1, &cursor)
        .await
        .unwrap();

    assert!(page.is_unchanged());
    assert_eq!(page.sync_token(), cursor);
    assert_eq!(page.reserved(), (0, cursor.len()));
    assert_eq!(pool.in_use(), (0, cursor.len()));
    drop(page);
    assert_eq!(pool.in_use(), (0, 0));
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn caldav_redirect_never_replays_a_sync_token_body_for_any_status() {
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let target_hits = Arc::new(AtomicUsize::new(0));
    let observed_token = Arc::new(AtomicUsize::new(0));
    let target = Arc::clone(&target_hits);
    let token = Arc::clone(&observed_token);
    let absolute_target = format!("http://{address}/target?token=redirect-secret");
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(any(move |request: Request| {
                let target = Arc::clone(&target);
                let token = Arc::clone(&token);
                let absolute_target = absolute_target.clone();
                async move {
                    if request.uri().path() == "/target" {
                        target.fetch_add(1, Ordering::SeqCst);
                        return (StatusCode::OK, "unexpected target").into_response();
                    }
                    let path = request.uri().path().to_owned();
                    let body = to_bytes(request.into_body(), 128 * 1024).await.unwrap();
                    if body
                        .windows(b"sync-secret".len())
                        .any(|w| w == b"sync-secret")
                    {
                        token.fetch_add(1, Ordering::SeqCst);
                    }
                    let status = path
                        .rsplit('/')
                        .next()
                        .and_then(|value| value.parse::<u16>().ok())
                        .unwrap_or(307);
                    let location = if status % 2 == 0 {
                        absolute_target.clone()
                    } else {
                        "/target?token=redirect-secret".to_owned()
                    };
                    let mut response =
                        (StatusCode::from_u16(status).unwrap(), Body::empty()).into_response();
                    response
                        .headers_mut()
                        .insert("location", HeaderValue::from_str(&location).unwrap());
                    response
                }
            })),
        )
        .await
        .unwrap();
    });

    for status in [301, 302, 303, 307, 308] {
        let backend = caldav::CalDavBackend::new(
            &CalendarAccount {
                url: format!("http://{address}/report/{status}"),
                token: "dav-secret".into(),
                allow_private_network: true,
                ..account("dav", CalendarProviderKind::CalDav)
            },
            adm(),
        );
        let error = backend
            .list_events(
                window().0,
                window().1,
                &caldav::scope_token(&[], "UTC", "sync-secret"),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            CalendarError::Policy("calendar redirect refused")
        ));
        assert!(!error.to_string().contains("redirect-secret"));
    }
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    assert_eq!(observed_token.load(Ordering::SeqCst), 5);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn redirect_locations_are_never_followed_across_origins_or_schemes() {
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_address = target_listener.local_addr().unwrap();
    let target_hits = Arc::new(AtomicUsize::new(0));
    let observed_target_hits = Arc::clone(&target_hits);
    let target_server = tokio::spawn(async move {
        axum::serve(
            target_listener,
            Router::new().fallback(any(move |_request: Request| {
                observed_target_hits.fetch_add(1, Ordering::SeqCst);
                async { (StatusCode::OK, "must not be followed") }
            })),
        )
        .await
        .unwrap();
    });

    let source_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source_address = source_listener.local_addr().unwrap();
    let source_hits = Arc::new(AtomicUsize::new(0));
    let observed_source_hits = Arc::clone(&source_hits);
    let target_location = format!("http://{target_address}/cross-origin?token=redirect-secret");
    let server = tokio::spawn(async move {
        axum::serve(
            source_listener,
            Router::new().fallback(any(move |request: Request| {
                let target_location = target_location.clone();
                observed_source_hits.fetch_add(1, Ordering::SeqCst);
                async move {
                    let location = match request.uri().path() {
                        "/301" => "/relative?token=redirect-secret".to_owned(),
                        "/302" => {
                            format!("http://{source_address}/same-origin?token=redirect-secret")
                        }
                        "/303" | "/307" => target_location,
                        // A Location can advertise a confidentiality downgrade;
                        // refusing the original response means it is never opened.
                        "/308" => {
                            "http://downgrade.invalid/calendar?token=redirect-secret".to_owned()
                        }
                        _ => String::new(),
                    };
                    let mut response =
                        (StatusCode::TEMPORARY_REDIRECT, Body::empty()).into_response();
                    *response.status_mut() = match request.uri().path() {
                        "/301" => StatusCode::MOVED_PERMANENTLY,
                        "/302" => StatusCode::FOUND,
                        "/303" => StatusCode::SEE_OTHER,
                        "/307" => StatusCode::TEMPORARY_REDIRECT,
                        _ => StatusCode::PERMANENT_REDIRECT,
                    };
                    response
                        .headers_mut()
                        .insert("location", HeaderValue::from_str(&location).unwrap());
                    response
                }
            })),
        )
        .await
        .unwrap();
    });

    for status in [301, 302, 303, 307, 308] {
        let backend = ics_url::IcsUrlBackend::new(
            &CalendarAccount {
                url: format!("http://{source_address}/{status}"),
                allow_private_network: true,
                ..account("remote", CalendarProviderKind::IcsUrl)
            },
            adm(),
        );
        assert!(matches!(
            backend
                .list_events(
                    window().0,
                    window().1,
                    &ics_url::stored_cursor("UTC", "sync-secret"),
                )
                .await
                .unwrap_err(),
            CalendarError::Policy("calendar redirect refused")
        ));
    }
    assert_eq!(source_hits.load(Ordering::SeqCst), 5);
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    server.abort();
    target_server.abort();
    let _ = server.await;
    let _ = target_server.await;
}

#[tokio::test]
async fn redirect_self_loops_are_refused_without_a_second_request() {
    use axum::{Router, extract::Request, http::StatusCode, response::IntoResponse, routing::any};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&hits);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(any(move |_request: Request| {
                observed.fetch_add(1, Ordering::SeqCst);
                async {
                    let mut response = (StatusCode::FOUND, ()).into_response();
                    response
                        .headers_mut()
                        .insert("location", "/loop".parse().unwrap());
                    response
                }
            })),
        )
        .await
        .unwrap();
    });

    for provider in [CalendarProviderKind::IcsUrl, CalendarProviderKind::CalDav] {
        let cfg = CalendarAccount {
            url: format!("http://{address}/loop"),
            allow_private_network: true,
            ..account("loop", provider)
        };
        let error = match provider {
            CalendarProviderKind::IcsUrl => ics_url::IcsUrlBackend::new(&cfg, adm())
                .list_events(window().0, window().1, "")
                .await
                .unwrap_err(),
            CalendarProviderKind::CalDav => caldav::CalDavBackend::new(&cfg, adm())
                .list_events(window().0, window().1, "")
                .await
                .unwrap_err(),
            _ => unreachable!(),
        };
        assert!(matches!(
            error,
            CalendarError::Policy("calendar redirect refused")
        ));
    }
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn caldav_token_recovery_is_one_bounded_retry_with_shared_deadline() {
    use axum::Router;
    use axum::body::Body;
    use axum::body::to_bytes;
    use axum::extract::Request;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    for recovery_status in [StatusCode::CONFLICT, StatusCode::INSUFFICIENT_STORAGE] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let observed = Arc::clone(&requests);
        let recorded = Arc::clone(&bodies);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().fallback(any(move |request: Request| {
                    let observed = Arc::clone(&observed);
                    let recorded = Arc::clone(&recorded);
                    async move {
                        let body = to_bytes(request.into_body(), 128 * 1024).await.unwrap();
                        recorded
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());
                        if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                            return (recovery_status, Body::empty()).into_response();
                        }
                        let mut response = (
                            StatusCode::MULTI_STATUS,
                            Body::from(
                                r#"<multistatus xmlns="DAV:"><sync-token>new-token</sync-token></multistatus>"#,
                            ),
                        )
                            .into_response();
                        response
                            .headers_mut()
                            .insert("content-type", HeaderValue::from_static("application/xml"));
                        response
                    }
                })),
            )
            .await
            .unwrap();
        });

        let backend = caldav::CalDavBackend::new(
            &CalendarAccount {
                url: format!("http://{address}/report"),
                allow_private_network: true,
                ..account("dav", CalendarProviderKind::CalDav)
            },
            adm(),
        );
        let page = backend
            .list_events(
                window().0,
                window().1,
                &caldav::scope_token(&[], "UTC", "expired-token"),
            )
            .await
            .unwrap();
        assert_eq!(
            page.sync_token(),
            caldav::scope_token(&[], "UTC", "new-token")
        );
        // Expired-token recovery is an authoritative snapshot even though the
        // server handed back a fresh token (THE-452).
        assert_eq!(page.mode(), PageMode::Snapshot);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        {
            let bodies = bodies.lock().unwrap();
            assert!(bodies[0].contains("expired-token"));
            assert!(!bodies[1].contains("expired-token"));
        }
        server.abort();
        let _ = server.await;
    }

    for recovery_status in [StatusCode::CONFLICT, StatusCode::INSUFFICIENT_STORAGE] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().fallback(any(move |_request: Request| {
                    let observed = Arc::clone(&observed);
                    async move {
                        let count = observed.fetch_add(1, Ordering::SeqCst);
                        // Each response fits the operation budget separately;
                        // together they exceed it. Resetting the deadline on
                        // recovery would therefore make this fetch succeed.
                        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                        if count == 0 {
                            return (recovery_status, Body::empty()).into_response();
                        }
                        (
                            StatusCode::MULTI_STATUS,
                            [("content-type", "application/xml")],
                            r#"<multistatus xmlns="DAV:"><sync-token>new-token</sync-token></multistatus>"#,
                        )
                            .into_response()
                    }
                })),
            )
            .await
            .unwrap();
        });
        let backend = caldav::CalDavBackend::new(
            &CalendarAccount {
                url: format!("http://{address}/report"),
                allow_private_network: true,
                ..account("dav", CalendarProviderKind::CalDav)
            },
            adm(),
        )
        .with_timeout_for_test(std::time::Duration::from_millis(250));
        let error = backend
            .list_events(
                window().0,
                window().1,
                &caldav::scope_token(&[], "UTC", "expired-token"),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, CalendarError::Timeout(_)), "got {error:?}");
        assert_eq!(requests.load(Ordering::SeqCst), 2, "no third REPORT");
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn caldav_delta_without_sync_token_falls_back_to_one_full_fetch() {
    let delta = multistatus(1, 0).replace("<d:sync-token>tok-next</d:sync-token>", "");
    let snapshot = multistatus(1, 0).replace("tok-next", "new-token");
    let (address, requests, server) = serve_caldav_delta_then_snapshot(delta, snapshot).await;
    let backend = caldav::CalDavBackend::new(&caldav_acct(address), adm());
    let page = backend
        .list_events(
            window().0,
            window().1,
            &caldav::scope_token(&[], "UTC", "old-token"),
        )
        .await
        .unwrap();
    assert_eq!(page.mode(), PageMode::Snapshot);
    assert_eq!(
        page.sync_token(),
        caldav::scope_token(&[], "UTC", "new-token")
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].1.contains("old-token"));
    assert!(!requests[1].1.contains("old-token"));
    drop(requests);
    server.abort();
}

#[tokio::test]
async fn oversized_chunked_and_encoded_calendar_bodies_are_rejected_before_parse() {
    use axum::Router;
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::any;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let exact_body = {
        let prefix = "BEGIN:VCALENDAR\nX-PADDING:";
        let suffix = "\nEND:VCALENDAR";
        let padding = crate::http::MAX_BODY_BYTES - prefix.len() - suffix.len();
        format!("{prefix}{}{suffix}", "x".repeat(padding))
    };
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(any(move |request: Request| {
                let exact_body = exact_body.clone();
                async move {
                    if request.uri().path() == "/encoded" {
                        let mut response = (StatusCode::OK, "not decoded").into_response();
                        response
                            .headers_mut()
                            .insert("content-type", HeaderValue::from_static("text/calendar"));
                        response
                            .headers_mut()
                            .insert("content-encoding", HeaderValue::from_static("gzip"));
                        return response;
                    }
                    if request.uri().path() == "/error" {
                        let stream = futures_util::stream::once(async {
                            Ok::<_, std::io::Error>(vec![b'e'; (8 << 10) + 1])
                        });
                        let mut response = Body::from_stream(stream).into_response();
                        *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                        return response;
                    }
                    if request.uri().path() == "/exact" {
                        let mut response = Body::from(exact_body).into_response();
                        response
                            .headers_mut()
                            .insert("content-type", HeaderValue::from_static("text/calendar"));
                        return response;
                    }
                    let size = (crate::http::MAX_BODY_BYTES) + 1;
                    let stream = futures_util::stream::once(async move {
                        Ok::<_, std::io::Error>(vec![b'x'; size])
                    });
                    let mut response = Body::from_stream(stream).into_response();
                    response
                        .headers_mut()
                        .insert("content-type", HeaderValue::from_static("text/calendar"));
                    response
                }
            })),
        )
        .await
        .unwrap();
    });

    for path in ["/chunked", "/exact", "/error", "/encoded"] {
        let backend = ics_url::IcsUrlBackend::new(
            &CalendarAccount {
                url: format!("http://{address}{path}"),
                allow_private_network: true,
                // Streaming 32 MiB over loopback on a loaded or slow guest can
                // outlast the default budget and surface as a Timeout, which
                // is not what this test pins; give the fetch ample time.
                timeout_secs: 120,
                ..account("remote", CalendarProviderKind::IcsUrl)
            },
            adm(),
        );
        let result = backend.list_events(window().0, window().1, "").await;
        if path == "/exact" {
            assert!(result.is_ok(), "exactly capped body should be readable");
            assert!(result.unwrap().events().is_empty());
        } else if path == "/encoded" {
            assert!(matches!(
                result.unwrap_err(),
                CalendarError::Policy("calendar response encoding refused")
            ));
        } else {
            let error = result.unwrap_err();
            assert!(
                matches!(error, CalendarError::BodyLimit(_)),
                "{path} must fail at the application-owned limit, got: {error}"
            );
        }
    }
    server.abort();
    let _ = server.await;
}

async fn raw_fixture_headers(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        assert!(headers.len() < crate::http::MAX_REQUEST_BYTES);
        headers.push(socket.read_u8().await.unwrap());
    }
    headers
}

#[tokio::test]
async fn declared_oversized_calendar_body_is_refused_without_reading_payload() {
    use tokio::io::AsyncWriteExt;
    for provider in [CalendarProviderKind::IcsUrl, CalendarProviderKind::CalDav] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _request = raw_fixture_headers(&mut socket).await;
            let (status, media) = if provider == CalendarProviderKind::CalDav {
                ("207 Multi-Status", "application/xml")
            } else {
                ("200 OK", "text/calendar")
            };
            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {media}\r\nContent-Length: {}\r\n\r\n",
                crate::http::MAX_BODY_BYTES + 1
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            // Never send the declared payload. Admission must reject headers
            // immediately instead of waiting for body/idle/operation timeout.
            std::future::pending::<()>().await;
        });
        let cfg = CalendarAccount {
            url: format!("http://{address}/declared"),
            allow_private_network: true,
            ..account("declared", provider)
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            match provider {
                CalendarProviderKind::IcsUrl => {
                    ics_url::IcsUrlBackend::new(&cfg, adm())
                        .list_events(window().0, window().1, "")
                        .await
                }
                _ => {
                    caldav::CalDavBackend::new(&cfg, adm())
                        .list_events(window().0, window().1, "")
                        .await
                }
            }
        })
        .await
        .expect("oversized headers must refuse without reading the body");
        assert!(
            matches!(result, Err(CalendarError::BodyLimit(_))),
            "{result:?}"
        );
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn declared_oversized_error_body_is_refused_without_waiting_for_payload() {
    use tokio::io::AsyncWriteExt;

    for provider in [CalendarProviderKind::IcsUrl, CalendarProviderKind::CalDav] {
        for status in [
            "401 Unauthorized",
            "403 Forbidden",
            "409 Conflict",
            "500 Internal Server Error",
            "507 Insufficient Storage",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = raw_fixture_headers(&mut socket).await;
                let (media, method) = if provider == CalendarProviderKind::CalDav {
                    ("application/xml", "REPORT")
                } else {
                    ("text/calendar", "GET")
                };
                let headers = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {media}\r\nContent-Length: {}\r\n\r\n",
                    crate::http::MAX_ERROR_BODY_BYTES + 1
                );
                assert!(
                    std::str::from_utf8(&request)
                        .unwrap_or_default()
                        .starts_with(method),
                    "backend must use the expected request method"
                );
                socket.write_all(headers.as_bytes()).await.unwrap();
                // A header-only error must be rejected at the diagnostic cap; do
                // not make the client wait for an absent body until its deadline.
                std::future::pending::<()>().await;
            });
            let cfg = CalendarAccount {
                url: format!("http://{address}/declared-error"),
                allow_private_network: true,
                ..account("declared-error", provider)
            };
            let result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                match provider {
                    CalendarProviderKind::IcsUrl => {
                        ics_url::IcsUrlBackend::new(&cfg, adm())
                            .list_events(
                                window().0,
                                window().1,
                                &ics_url::stored_cursor("UTC", "prior-token"),
                            )
                            .await
                    }
                    _ => {
                        caldav::CalDavBackend::new(&cfg, adm())
                            .list_events(
                                window().0,
                                window().1,
                                &caldav::scope_token(&[], "UTC", "prior-token"),
                            )
                            .await
                    }
                }
            })
            .await
            .expect("oversized error headers must refuse without reading the body");
            assert!(
                matches!(result, Err(CalendarError::BodyLimit(_))),
                "{result:?}"
            );
            server.abort();
            let _ = server.await;
        }
    }
}

#[tokio::test]
async fn gateway_error_media_is_discarded_without_parsing_or_disclosure() {
    use axum::{Router, http::StatusCode, routing::any};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(any(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    [("content-type", "text/html")],
                    "<html>secret-gateway-token</html>",
                )
            })),
        )
        .await
        .unwrap();
    });
    for provider in [CalendarProviderKind::IcsUrl, CalendarProviderKind::CalDav] {
        let cfg = CalendarAccount {
            url: format!("http://{address}/error"),
            allow_private_network: true,
            ..account("gateway", provider)
        };
        let result = match provider {
            CalendarProviderKind::IcsUrl => {
                ics_url::IcsUrlBackend::new(&cfg, adm())
                    .list_events(window().0, window().1, "")
                    .await
            }
            _ => {
                caldav::CalDavBackend::new(&cfg, adm())
                    .list_events(window().0, window().1, "")
                    .await
            }
        };
        let error = result.unwrap_err();
        assert!(matches!(error, CalendarError::Auth(_)), "{error:?}");
        assert!(!format!("{error:?}").contains("secret-gateway-token"));
    }
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn caldav_body_limits_cover_exact_chunked_and_error_responses() {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let exact_prefix = b"<multistatus xmlns=\"DAV:\"><sync-token>exact</sync-token><!--";
    let exact_suffix = b"--></multistatus>";
    let mut exact = Vec::with_capacity(crate::http::MAX_BODY_BYTES);
    exact.extend_from_slice(exact_prefix);
    exact.extend(std::iter::repeat_n(
        b'x',
        crate::http::MAX_BODY_BYTES - exact_prefix.len() - exact_suffix.len(),
    ));
    exact.extend_from_slice(exact_suffix);
    let exact = Arc::new(exact);
    let oversized = Arc::new(vec![b'x'; crate::http::MAX_BODY_BYTES + 1]);
    let server = tokio::spawn({
        let exact = Arc::clone(&exact);
        let oversized = Arc::clone(&oversized);
        async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let exact = Arc::clone(&exact);
                let oversized = Arc::clone(&oversized);
                tokio::spawn(async move {
                    let request = raw_fixture_headers(&mut socket).await;
                    // Consume the REPORT body before closing the socket.
                    // Closing with unread request bytes can reset TCP and
                    // truncate an otherwise exactly-sized valid response.
                    let headers = std::str::from_utf8(&request).unwrap();
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    assert!(length <= crate::http::MAX_REQUEST_BYTES);
                    let mut request_body = vec![0; length];
                    socket.read_exact(&mut request_body).await.unwrap();
                    let path = request
                        .split(|byte| *byte == b' ')
                        .nth(1)
                        .and_then(|path| std::str::from_utf8(path).ok())
                        .unwrap_or_default();
                    let (status, body, chunked) = match path {
                        "/dav-exact" => ("207 Multi-Status", exact.as_slice(), false),
                        "/dav-error" => ("500 Internal Server Error", oversized.as_slice(), true),
                        _ => ("207 Multi-Status", oversized.as_slice(), true),
                    };
                    let transfer = if chunked {
                        "Transfer-Encoding: chunked\r\n"
                    } else {
                        ""
                    };
                    let length = if chunked {
                        String::new()
                    } else {
                        format!("Content-Length: {}\r\n", body.len())
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\n{transfer}{length}Connection: close\r\n\r\n"
                    );
                    if socket.write_all(header.as_bytes()).await.is_err() {
                        return;
                    }
                    if chunked {
                        for chunk in body.chunks(64 * 1024) {
                            if socket
                                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                                .await
                                .is_err()
                            {
                                return;
                            }
                            if socket.write_all(chunk).await.is_err()
                                || socket.write_all(b"\r\n").await.is_err()
                            {
                                return;
                            }
                        }
                        let _ = socket.write_all(b"0\r\n\r\n").await;
                    } else {
                        let _ = socket.write_all(body).await;
                    }
                });
            }
        }
    });

    let exact_result = caldav::CalDavBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/dav-exact"),
            allow_private_network: true,
            ..account("dav-exact", CalendarProviderKind::CalDav)
        },
        adm(),
    )
    .list_events(window().0, window().1, "")
    .await;
    assert!(
        exact_result.is_ok(),
        "exactly capped CalDAV body must parse: {exact_result:?}"
    );

    for path in ["/dav-oversized", "/dav-error"] {
        let error = caldav::CalDavBackend::new(
            &CalendarAccount {
                url: format!("http://{address}{path}"),
                allow_private_network: true,
                ..account("dav-limit", CalendarProviderKind::CalDav)
            },
            adm(),
        )
        .list_events(window().0, window().1, "")
        .await
        .unwrap_err();
        assert!(
            matches!(error, CalendarError::BodyLimit(_)),
            "{path} must stop at the application-owned cap: {error:?}"
        );
    }
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn both_remote_backends_refuse_literal_non_public_addresses_before_connecting() {
    for (provider, url) in [
        (CalendarProviderKind::IcsUrl, "http://127.0.0.1:9/feed"),
        (CalendarProviderKind::IcsUrl, "http://0.0.0.0:9/feed"),
        (CalendarProviderKind::IcsUrl, "http://[::1]:9/feed"),
        (CalendarProviderKind::IcsUrl, "http://[::]:9/feed"),
        (
            CalendarProviderKind::IcsUrl,
            "http://[::ffff:127.0.0.1]:9/feed",
        ),
        (CalendarProviderKind::CalDav, "http://127.0.0.1:9/dav"),
        (CalendarProviderKind::CalDav, "http://0.0.0.0:9/dav"),
        (CalendarProviderKind::CalDav, "http://[::1]:9/dav"),
        (CalendarProviderKind::CalDav, "http://[::]:9/dav"),
        (
            CalendarProviderKind::CalDav,
            "http://[::ffff:127.0.0.1]:9/dav",
        ),
    ] {
        let backend = match provider {
            CalendarProviderKind::IcsUrl => ics_url::IcsUrlBackend::new(
                &CalendarAccount {
                    url: url.into(),
                    ..account("remote", provider)
                },
                adm(),
            ),
            CalendarProviderKind::CalDav => {
                let backend = caldav::CalDavBackend::new(
                    &CalendarAccount {
                        url: url.into(),
                        ..account("remote", provider)
                    },
                    adm(),
                );
                let error = backend
                    .list_events(window().0, window().1, "")
                    .await
                    .unwrap_err();
                assert!(matches!(
                    error,
                    CalendarError::Policy("calendar destination refused")
                ));
                continue;
            }
            _ => unreachable!(),
        };
        let error = backend
            .list_events(window().0, window().1, "")
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            CalendarError::Policy("calendar destination refused")
        ));
    }
}

#[tokio::test]
async fn media_encoding_and_shared_pool_policies_apply_to_real_backends() {
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::sync::{Arc, Mutex};

    let records = Arc::new(Mutex::new(Vec::<(
        String,
        String,
        Option<String>,
        String,
        bool,
    )>::new()));
    let observed = Arc::clone(&records);
    let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = CountingListener {
        inner: tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        accepts: Arc::clone(&accepts),
    };
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(any(move |request: Request| {
                let observed = Arc::clone(&observed);
                async move {
                    let path = request.uri().path().to_owned();
                    let uri = request.uri().to_string();
                    let auth = request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let etag = request
                        .headers()
                        .get("if-none-match")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let cookie = request.headers().contains_key("cookie");
                    let body = to_bytes(request.into_body(), 128 * 1024).await.unwrap();
                    let body = String::from_utf8_lossy(&body).into_owned();
                    observed
                        .lock()
                        .unwrap()
                        .push((uri, auth, etag, body, cookie));
                    let is_dav = path.starts_with("/dav-") || path == "/dav";
                    let mut response = if is_dav {
                        (
                            StatusCode::MULTI_STATUS,
                            Body::from(
                                r#"<multistatus xmlns="DAV:"><sync-token>dav-new</sync-token></multistatus>"#,
                            ),
                        )
                            .into_response()
                    } else {
                        (StatusCode::OK, Body::from(ONE_EVENT)).into_response()
                    };
                    let content_type = match path.as_str() {
                        "/ics-application-calendar" => "application/calendar; charset=utf-8",
                        "/ics-application-ics" => "application/ics; charset=utf-8",
                        "/ics-text-plain" => "text/plain; charset=utf-8",
                        "/dav-text-xml" => "text/xml; charset=utf-8",
                        "/dav-application-dav" => "application/dav+xml; charset=utf-8",
                        _ if is_dav => "Application/XML; charset=utf-8",
                        _ => "TEXT/CALENDAR; charset=utf-8",
                    };
                    response
                        .headers_mut()
                        .insert("content-type", HeaderValue::from_static(content_type));
                    if path == "/encoding" {
                        response
                            .headers_mut()
                            .append("content-encoding", HeaderValue::from_static("identity"));
                        response
                            .headers_mut()
                            .append("content-encoding", HeaderValue::from_static("gzip"));
                    } else {
                        response
                            .headers_mut()
                            .insert("set-cookie", HeaderValue::from_static("calendar=one"));
                        response
                            .headers_mut()
                            .insert("etag", HeaderValue::from_static("next-validator"));
                    }
                    if path == "/repeat-content-type" {
                        response
                            .headers_mut()
                            .append("content-type", HeaderValue::from_static("text/calendar"));
                    }
                    response
                }
            })),
        )
        .await
        .unwrap();
    });

    let config = |first_query: &str, second_query: &str| CalendarConfig {
        home_zone: "UTC".into(),
        accounts: vec![
            CalendarAccount {
                name: "first".into(),
                provider: CalendarProviderKind::IcsUrl,
                url: format!("http://{address}/feed?account={first_query}"),
                username: "first-user".into(),
                token: "first-secret".into(),
                allow_private_network: true,
                ..Default::default()
            },
            CalendarAccount {
                name: "second".into(),
                provider: CalendarProviderKind::IcsUrl,
                url: format!("http://{address}/feed?account={second_query}"),
                username: "second-user".into(),
                token: "second-secret".into(),
                allow_private_network: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let tokens = std::collections::BTreeMap::from([
        (
            "first".to_owned(),
            ics_url::stored_cursor("UTC", "first-validator"),
        ),
        (
            "second".to_owned(),
            ics_url::stored_cursor("UTC", "second-validator"),
        ),
    ]);
    router(&config("first-query", "second-query"))
        .list_events(window().0, window().1, &tokens)
        .await;
    // Rebuilding the router/backends must still clone the same process pool;
    // credentials and validators remain request-local.
    router(&config("first-query", "second-query"))
        .list_events(window().0, window().1, &tokens)
        .await;

    let dav = caldav::CalDavBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/dav?account=dav-query"),
            token: "dav-secret".into(),
            allow_private_network: true,
            ..account("dav", CalendarProviderKind::CalDav)
        },
        adm(),
    );
    // A stored cursor is scope-bound (THE-738); a raw token reads as stale.
    dav.list_events(
        window().0,
        window().1,
        &caldav::scope_token(&[], "UTC", "dav-sync-secret"),
    )
    .await
    .unwrap();

    for path in [
        "/feed",
        "/ics-application-calendar",
        "/ics-application-ics",
        "/ics-text-plain",
    ] {
        ics_url::IcsUrlBackend::new(
            &CalendarAccount {
                url: format!("http://{address}{path}"),
                allow_private_network: true,
                ..account("mime", CalendarProviderKind::IcsUrl)
            },
            adm(),
        )
        .list_events(window().0, window().1, "")
        .await
        .unwrap();
    }
    for path in ["/dav", "/dav-text-xml", "/dav-application-dav"] {
        caldav::CalDavBackend::new(
            &CalendarAccount {
                url: format!("http://{address}{path}"),
                allow_private_network: true,
                ..account("mime-dav", CalendarProviderKind::CalDav)
            },
            adm(),
        )
        .list_events(window().0, window().1, "")
        .await
        .unwrap();
    }

    let encoded = ics_url::IcsUrlBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/encoding"),
            allow_private_network: true,
            ..account("encoded", CalendarProviderKind::IcsUrl)
        },
        adm(),
    );
    let error = encoded
        .list_events(window().0, window().1, "")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CalendarError::Policy("calendar response encoding refused")
    ));
    let repeated = ics_url::IcsUrlBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/repeat-content-type"),
            allow_private_network: true,
            ..account("repeated", CalendarProviderKind::IcsUrl)
        },
        adm(),
    )
    .list_events(window().0, window().1, "")
    .await
    .unwrap_err();
    assert!(matches!(
        repeated,
        CalendarError::Policy("calendar response content type refused")
    ));

    {
        let records = records.lock().unwrap();
        let first_records: Vec<_> = records
            .iter()
            .filter(|record| record.0.contains("account=first-query"))
            .collect();
        let second_records: Vec<_> = records
            .iter()
            .filter(|record| record.0.contains("account=second-query"))
            .collect();
        assert_eq!(first_records.len(), 2);
        assert_eq!(second_records.len(), 2);
        assert!(
            first_records
                .iter()
                .all(|record| record.1.starts_with("Basic "))
        );
        assert!(
            second_records
                .iter()
                .all(|record| record.1.starts_with("Basic "))
        );
        assert_ne!(first_records[0].1, second_records[0].1);
        assert!(
            first_records
                .iter()
                .any(|record| record.2.as_deref() == Some("first-validator"))
        );
        assert!(
            second_records
                .iter()
                .any(|record| record.2.as_deref() == Some("second-validator"))
        );
        assert!(
            records
                .iter()
                .any(|record| record.0.contains("account=dav-query"))
        );
        assert!(
            records
                .iter()
                .any(|record| record.3.contains("dav-sync-secret"))
        );
        assert!(
            records.iter().all(|record| !record.4),
            "pool must not retain cookies"
        );
        assert!(accepts.load(std::sync::atomic::Ordering::SeqCst) < records.len());
    }
    server.abort();
    let _ = server.await;
}

// --- the ics backend --------------------------------------------------------

#[test]
fn an_ics_file_is_parsed() {
    let t = Tmp::new("file");
    let f = t.0.join("work.ics");
    std::fs::write(&f, ONE_EVENT).unwrap();
    let (from, to) = window();
    let page = block_on(ics_backend(&f.display().to_string()).list_events(from, to, "")).unwrap();
    assert_eq!(page.events().len(), 1);
    assert_eq!(page.events()[0].title, "Standup");
}

#[test]
fn a_truncated_ics_file_fails_the_whole_account() {
    let t = Tmp::new("ics-truncated");
    let path = t.0.join("calendar.ics");
    std::fs::write(
        &path,
        "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:partial\nDTSTART:20260821T090000Z\n",
    )
    .unwrap();
    let (from, to) = window();
    let err =
        block_on(ics_backend(&path.display().to_string()).list_events(from, to, "")).unwrap_err();
    assert!(matches!(err, CalendarError::Parse(_)), "{err:?}");
    assert!(err.to_string().contains(&path.display().to_string()));
}

#[cfg(unix)]
#[test]
fn local_ics_symlinks_are_refused_as_incomplete_sources() {
    let t = Tmp::new("ics-symlink");
    let target = t.0.join("target.ics");
    let link = t.0.join("calendar.ics");
    std::fs::write(&target, ONE_EVENT).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let (from, to) = window();
    let err =
        block_on(ics_backend(&link.display().to_string()).list_events(from, to, "")).unwrap_err();
    assert!(matches!(err, CalendarError::Io(_)), "{err:?}");
    assert!(err.to_string().contains("symlink"), "{err}");
}

#[test]
fn local_ics_invalid_utf8_fails_the_whole_account() {
    let t = Tmp::new("ics-utf8");
    let path = t.0.join("calendar.ics");
    std::fs::write(&path, b"BEGIN:VCALENDAR\n\xff\nEND:VCALENDAR\n").unwrap();
    let (from, to) = window();
    let err =
        block_on(ics_backend(&path.display().to_string()).list_events(from, to, "")).unwrap_err();
    assert!(matches!(err, CalendarError::Io(_)), "{err:?}");
}

#[test]
fn a_directory_of_ics_files_is_read_as_one_calendar() {
    // This is the vdir layout vdirsyncer and khal write, so supporting it means
    // those users need no extra configuration at all.
    let t = Tmp::new("vdir");
    std::fs::write(t.0.join("a.ics"), ONE_EVENT).unwrap();
    std::fs::write(
        t.0.join("b.ics"),
        ONE_EVENT
            .replace("UID:e1", "UID:e2")
            .replace("Standup", "Retro"),
    )
    .unwrap();
    // A non-.ics file in the same directory is ignored, not parsed as junk.
    std::fs::write(t.0.join("color"), "#ff0000").unwrap();

    let (from, to) = window();
    let page = block_on(ics_backend(&t.0.display().to_string()).list_events(from, to, "")).unwrap();
    let mut titles: Vec<_> = page.events().iter().map(|e| e.title.clone()).collect();
    titles.sort();
    assert_eq!(titles, vec!["Retro", "Standup"]);
}

#[test]
fn a_missing_path_is_a_non_transient_io_error() {
    let (from, to) = window();
    let err =
        block_on(ics_backend("/definitely/not/here.ics").list_events(from, to, "")).unwrap_err();
    assert!(matches!(err, CalendarError::Io(_)), "got {err:?}");
    assert!(
        !err.is_transient(),
        "config mistakes must not look like blips"
    );
}

#[test]
fn the_ics_backend_advertises_no_write_capabilities() {
    let b = ics_backend("/tmp/x.ics");
    assert_eq!(b.caps(), CalendarCaps::default());
    assert_eq!(b.provider_id(), "ics");
    // And the defaulted write methods really do refuse.
    let e = thegn_core::calendar::CalEvent::new(
        "u",
        "t",
        thegn_core::calendar::EventTime::Date {
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 21).unwrap(),
        },
        thegn_core::calendar::EventTime::Date {
            date: chrono::NaiveDate::from_ymd_opt(2026, 8, 22).unwrap(),
        },
    );
    assert!(matches!(
        block_on(b.create_event(&e)),
        Err(CalendarError::Unsupported(_))
    ));
    assert!(matches!(
        block_on(b.delete_event("x", EditScope::AllInstances)),
        Err(CalendarError::Unsupported(_))
    ));
}

// --- the router -------------------------------------------------------------

type TimedAccount = (
    String,
    FetchClass,
    &'static str,
    std::time::Duration,
    bool,
    std::sync::Arc<ActiveFetches>,
);

fn timed_router(accounts: Vec<TimedAccount>) -> CalendarRouter {
    CalendarRouter::from_test_backends(
        accounts
            .into_iter()
            .map(|(name, class, provider, delay, fail, active)| {
                (name, class, timed_fake(provider, delay, fail, active))
            })
            .collect(),
    )
}

fn calendar_window() -> thegn_core::calendar::CalendarWindow {
    let (from, to) = window();
    thegn_core::calendar::CalendarWindow::new(from, to, thegn_core::calendar::Tz::UTC).unwrap()
}

#[tokio::test(start_paused = true)]
async fn parallel_fast_account_applies_before_slow_sibling() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(vec![
        (
            "slow".into(),
            FetchClass::Network,
            "slow-provider",
            std::time::Duration::from_secs(120),
            true,
            active.clone(),
        ),
        (
            "fast".into(),
            FetchClass::Network,
            "fast-provider",
            std::time::Duration::ZERO,
            false,
            active,
        ),
    ]);
    let start = tokio::time::Instant::now();
    let mut completed = Vec::new();
    router
        .list_events_each(calendar_window(), &BTreeMap::new(), |result| {
            completed.push((result.account, tokio::time::Instant::now()));
        })
        .await;
    assert_eq!(completed[0].0, "fast");
    assert_eq!(completed[0].1, start);
    assert_eq!(completed[1].0, "slow");
    assert_eq!(
        completed[1].1.duration_since(start),
        std::time::Duration::from_secs(120)
    );
}

#[tokio::test(start_paused = true)]
async fn paused_clock_persists_fast_result_while_hung_sibling_runs() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(vec![
        (
            "hung".into(),
            FetchClass::Network,
            "slow-provider",
            std::time::Duration::from_secs(100_000),
            false,
            active.clone(),
        ),
        (
            "fast".into(),
            FetchClass::Network,
            "fast-provider",
            std::time::Duration::from_secs(1),
            false,
            active.clone(),
        ),
    ]);
    let (persisted_tx, persisted_rx) = tokio::sync::oneshot::channel();
    let start = tokio::time::Instant::now();
    let pass = tokio::spawn(async move {
        let mut persisted_tx = Some(persisted_tx);
        router
            .list_events_pass(
                calendar_window(),
                &BTreeMap::new(),
                || true,
                |result| {
                    if result.account == "fast"
                        && let Some(tx) = persisted_tx.take()
                    {
                        tx.send(tokio::time::Instant::now()).unwrap();
                    }
                },
            )
            .await
    });

    // Poll once to launch both accounts, then move only the fast account's
    // clock forward. The pass must remain in flight for the hung sibling.
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    let persisted_at = persisted_rx.await.unwrap();
    assert_eq!(
        persisted_at.duration_since(start),
        std::time::Duration::from_secs(1)
    );
    assert!(
        !pass.is_finished(),
        "the hung sibling must still hold the pass"
    );
    assert_eq!(active.active.load(std::sync::atomic::Ordering::SeqCst), 1);

    pass.abort();
    assert!(
        pass.await.is_err(),
        "aborting the pass must cancel its future"
    );
}

#[tokio::test(start_paused = true)]
async fn parallel_network_cap_is_never_exceeded() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(
        (0..8)
            .map(|index| {
                (
                    format!("network-{index}"),
                    FetchClass::Network,
                    "ics-url",
                    std::time::Duration::from_secs(1),
                    false,
                    active.clone(),
                )
            })
            .collect(),
    );
    let mut completed = 0;
    router
        .list_events_each(calendar_window(), &BTreeMap::new(), |result| {
            assert!(result.result.is_ok());
            completed += 1;
        })
        .await;
    assert_eq!(active.max.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert_eq!(completed, 8);
}

#[tokio::test(start_paused = true)]
async fn parallel_results_keep_per_account_identity() {
    // Positive control: this pins the existing per-account provider and name stamping.
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(vec![
        (
            "one".into(),
            FetchClass::Network,
            "ics-url",
            std::time::Duration::from_secs(3),
            false,
            active.clone(),
        ),
        (
            "two".into(),
            FetchClass::Command,
            "command",
            std::time::Duration::from_secs(1),
            false,
            active.clone(),
        ),
        (
            "three".into(),
            FetchClass::Local,
            "ics",
            std::time::Duration::from_secs(2),
            false,
            active,
        ),
    ]);
    let mut identities = Vec::new();
    router
        .list_events_each(calendar_window(), &BTreeMap::new(), |result| {
            identities.push((result.account, result.provider));
        })
        .await;
    identities.sort_unstable();
    assert_eq!(
        identities,
        vec![
            ("one".into(), "ics-url"),
            ("three".into(), "ics"),
            ("two".into(), "command")
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn parallel_command_accounts_run_one_at_a_time() {
    // Positive control: command and local accounts were already serialized on main.
    let commands = std::sync::Arc::new(ActiveFetches::default());
    let locals = std::sync::Arc::new(ActiveFetches::default());
    let mut accounts = (0..3)
        .map(|index| {
            (
                format!("command-{index}"),
                FetchClass::Command,
                "command",
                std::time::Duration::from_secs(1),
                false,
                commands.clone(),
            )
        })
        .collect::<Vec<_>>();
    accounts.extend((0..2).map(|index| {
        (
            format!("local-{index}"),
            FetchClass::Local,
            "ics",
            std::time::Duration::from_secs(1),
            false,
            locals.clone(),
        )
    }));
    let router = timed_router(accounts);
    let mut completed = 0;
    router
        .list_events_each(calendar_window(), &BTreeMap::new(), |_| completed += 1)
        .await;
    assert_eq!(commands.max.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(locals.max.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(completed, 5);
}

#[tokio::test(start_paused = true)]
async fn repeated_ticks_do_not_starve_command_or_local_accounts() {
    let network = std::sync::Arc::new(ActiveFetches::default());
    let command = std::sync::Arc::new(ActiveFetches::default());
    let local = std::sync::Arc::new(ActiveFetches::default());
    let mut accounts = (0..8)
        .map(|index| {
            (
                format!("network-{index}"),
                FetchClass::Network,
                "ics-url",
                std::time::Duration::from_secs(5),
                false,
                network.clone(),
            )
        })
        .collect::<Vec<_>>();
    accounts.push((
        "command".into(),
        FetchClass::Command,
        "command",
        std::time::Duration::from_secs(1),
        false,
        command.clone(),
    ));
    accounts.push((
        "local".into(),
        FetchClass::Local,
        "ics",
        std::time::Duration::from_secs(1),
        false,
        local.clone(),
    ));
    let router = timed_router(accounts);

    for tick in 0..6 {
        let mut completed = Vec::new();
        router
            .list_events_pass(
                calendar_window(),
                &BTreeMap::new(),
                || true,
                |result| completed.push(result.account),
            )
            .await;

        let first_network = completed
            .iter()
            .position(|account| account.starts_with("network-"))
            .expect("a network account must complete");
        for account in ["command", "local"] {
            let position = completed
                .iter()
                .position(|candidate| candidate == account)
                .unwrap_or_else(|| panic!("{account} was starved on tick {tick}"));
            assert!(
                position < first_network,
                "{account} was starved behind network work on tick {tick}: {completed:?}"
            );
        }
    }
    assert_eq!(command.max.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(local.max.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn superseded_pass_starts_no_further_account() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(
        (0..3)
            .map(|index| {
                (
                    format!("command-{index}"),
                    FetchClass::Command,
                    "command",
                    std::time::Duration::from_secs(1),
                    false,
                    active.clone(),
                )
            })
            .collect(),
    );
    let done = std::cell::Cell::new(0_usize);
    let start = tokio::time::Instant::now();
    let skipped = router
        .list_events_each_while(
            calendar_window(),
            &BTreeMap::new(),
            || done.get() == 0,
            |_| done.set(done.get() + 1),
        )
        .await;

    assert_eq!(skipped, 2);
    assert_eq!(done.get(), 1);
    assert_eq!(
        tokio::time::Instant::now().duration_since(start),
        std::time::Duration::from_secs(1)
    );
}

#[tokio::test(start_paused = true)]
async fn a_pass_superseded_before_start_fetches_nothing() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(
        (0..2)
            .map(|index| {
                (
                    format!("network-{index}"),
                    FetchClass::Network,
                    "ics-url",
                    std::time::Duration::from_secs(1),
                    false,
                    active.clone(),
                )
            })
            .collect(),
    );
    let done = std::cell::Cell::new(0_usize);
    let skipped = router
        .list_events_each_while(
            calendar_window(),
            &BTreeMap::new(),
            || false,
            |_| done.set(done.get() + 1),
        )
        .await;

    assert_eq!(skipped, 2);
    assert_eq!(done.get(), 0);
    assert_eq!(active.max.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn an_unsuperseded_pass_matches_list_events_each() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(
        (0..8)
            .map(|index| {
                (
                    format!("network-{index}"),
                    FetchClass::Network,
                    "ics-url",
                    std::time::Duration::from_secs(1),
                    false,
                    active.clone(),
                )
            })
            .collect(),
    );
    let mut done = 0;
    let skipped = router
        .list_events_each_while(calendar_window(), &BTreeMap::new(), || true, |_| done += 1)
        .await;

    assert_eq!(skipped, 0);
    assert_eq!(done, 8);
    assert_eq!(active.max.load(std::sync::atomic::Ordering::SeqCst), 4);
}

#[tokio::test(start_paused = true)]
async fn pass_deadline_abandons_a_hung_account_and_still_applies_its_fast_sibling() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(vec![
        (
            "hung".into(),
            FetchClass::Network,
            "ics-url",
            std::time::Duration::from_secs(100_000),
            false,
            active.clone(),
        ),
        (
            "fast".into(),
            FetchClass::Network,
            "ics-url",
            std::time::Duration::ZERO,
            false,
            active,
        ),
    ]);
    let start = tokio::time::Instant::now();
    let mut got = Vec::new();
    let skipped = router
        .list_events_each_while_bounded(
            calendar_window(),
            &BTreeMap::new(),
            || true,
            std::time::Duration::from_secs(30),
            |result| {
                let pass_timeout = matches!(
                    &result.result,
                    Err(CalendarError::Timeout("calendar pass deadline"))
                );
                got.push((
                    result.account,
                    result.result.is_ok(),
                    pass_timeout,
                    tokio::time::Instant::now(),
                ));
            },
        )
        .await;

    assert_eq!(skipped, 0);
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].0, "fast");
    assert!(got[0].1);
    assert!(!got[0].2);
    assert_eq!(got[0].3, start);
    assert_eq!(got[1].0, "hung");
    assert!(!got[1].1);
    assert!(got[1].2);
    assert_eq!(
        got[1].3.duration_since(start),
        std::time::Duration::from_secs(30)
    );
}

#[tokio::test(start_paused = true)]
async fn pass_deadline_reports_the_hung_duplicate_name_account_not_its_finished_twin() {
    // Names are validated unique only by `thegn config validate`; the runtime
    // still builds duplicates. The finished account must clear its own pending
    // entry, not the first entry that shares its name.
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(vec![
        (
            "x".into(),
            FetchClass::Network,
            "hung-provider",
            std::time::Duration::from_secs(100_000),
            false,
            active.clone(),
        ),
        (
            "x".into(),
            FetchClass::Command,
            "fast-provider",
            std::time::Duration::ZERO,
            false,
            active,
        ),
    ]);
    let mut got = Vec::new();
    router
        .list_events_each_while_bounded(
            calendar_window(),
            &BTreeMap::new(),
            || true,
            std::time::Duration::from_secs(30),
            |result| got.push((result.provider, result.result.is_ok())),
        )
        .await;

    assert_eq!(got, vec![("fast-provider", true), ("hung-provider", false)]);
}

#[tokio::test(start_paused = true)]

async fn pass_deadline_tracks_same_named_accounts_by_scheduled_identity() {
    use axum::Router;
    use axum::extract::Request;
    use axum::routing::any;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(any(|_request: Request| async {
                std::future::pending::<axum::response::Response>().await
            })),
        )
        .await
        .unwrap();
    });

    let tmp = Tmp::new("duplicate-calendar-name");
    let path = tmp.0.join("local.ics");
    std::fs::write(&path, ics_feed(1)).unwrap();
    let cfg = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                url: format!("http://{address}/calendar"),
                allow_private_network: true,
                ..account("same-name", CalendarProviderKind::IcsUrl)
            },
            CalendarAccount {
                path: path.display().to_string(),
                ..account("same-name", CalendarProviderKind::Ics)
            },
        ],
        ..CalendarConfig::default()
    };
    let router = router(&cfg);
    let mut got = Vec::new();
    let stats = router
        .list_events_pass_bounded(
            calendar_window(),
            &BTreeMap::new(),
            || true,
            std::time::Duration::from_secs(30),
            |result| {
                got.push((
                    result.provider,
                    matches!(
                        result.result,
                        Err(CalendarError::Timeout("calendar pass deadline"))
                    ),
                ));
            },
        )
        .await;

    assert_eq!(stats.completed, 1);
    assert_eq!(stats.abandoned, 1);
    assert_eq!(got.len(), 2);
    assert!(got.contains(&("ics", false)));
    assert!(got.contains(&("ics_url", true)));
    server.abort();
    let _ = server.await;
}

#[tokio::test(start_paused = true)]
async fn pass_deadline_leaves_queued_accounts_unstarted() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(
        (0..3)
            .map(|index| {
                (
                    format!("command-{index}"),
                    FetchClass::Command,
                    "command",
                    std::time::Duration::from_secs(100_000),
                    false,
                    active.clone(),
                )
            })
            .collect(),
    );
    let mut got = Vec::new();
    let skipped = router
        .list_events_each_while_bounded(
            calendar_window(),
            &BTreeMap::new(),
            || true,
            std::time::Duration::from_secs(30),
            |result| {
                got.push((
                    result.account,
                    matches!(
                        &result.result,
                        Err(CalendarError::Timeout("calendar pass deadline"))
                    ),
                ));
            },
        )
        .await;

    assert_eq!(skipped, 2);
    assert_eq!(got.len(), 1);
    assert!(got[0].1);
    assert_eq!(active.max.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn pass_deadline_does_not_change_a_pass_that_finishes_in_time() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let router = timed_router(
        (0..8)
            .map(|index| {
                (
                    format!("network-{index}"),
                    FetchClass::Network,
                    "ics-url",
                    std::time::Duration::from_secs(1),
                    false,
                    active.clone(),
                )
            })
            .collect(),
    );
    let start = tokio::time::Instant::now();
    let mut got = Vec::new();
    let skipped = router
        .list_events_each_while_bounded(
            calendar_window(),
            &BTreeMap::new(),
            || true,
            super::CALENDAR_PASS_DEADLINE,
            |result| got.push(result.result.is_ok()),
        )
        .await;

    assert_eq!(skipped, 0);
    assert_eq!(got.len(), 8);
    assert!(got.iter().all(|result| *result));
    assert_eq!(
        tokio::time::Instant::now().duration_since(start),
        std::time::Duration::from_secs(2)
    );
}

fn pass_stats_accounts(
    count: usize,
    class: FetchClass,
    provider: &'static str,
    delay: std::time::Duration,
    fail_first: bool,
) -> CalendarRouter {
    let active = std::sync::Arc::new(ActiveFetches::default());
    timed_router(
        (0..count)
            .map(|index| {
                (
                    format!("account-{index}"),
                    class,
                    provider,
                    delay,
                    fail_first && index == 0,
                    active.clone(),
                )
            })
            .collect(),
    )
}

#[tokio::test(start_paused = true)]
async fn pass_stats_count_an_all_success_pass_and_the_network_cap() {
    let router = pass_stats_accounts(
        8,
        FetchClass::Network,
        "ics-url",
        std::time::Duration::from_secs(1),
        false,
    );
    let stats = router
        .list_events_pass(calendar_window(), &BTreeMap::new(), || true, |_| {})
        .await;
    assert_eq!(
        stats,
        PassStats {
            accounts: 8,
            started: 8,
            completed: 8,
            failed: 0,
            abandoned: 0,
            skipped: 0,
            peak_active: 4,
        }
    );
}

#[tokio::test(start_paused = true)]
async fn pass_stats_split_completed_from_failed() {
    let router = pass_stats_accounts(
        2,
        FetchClass::Network,
        "ics-url",
        std::time::Duration::from_secs(1),
        true,
    );
    let stats = router
        .list_events_pass(calendar_window(), &BTreeMap::new(), || true, |_| {})
        .await;
    assert_eq!(stats.started, 2);
    assert_eq!(stats.completed, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.abandoned, 0);
}

#[tokio::test(start_paused = true)]
async fn pass_stats_report_a_deadline_cut_as_abandoned_and_skipped() {
    let router = pass_stats_accounts(
        3,
        FetchClass::Command,
        "command",
        std::time::Duration::from_secs(100_000),
        false,
    );
    let stats = router
        .list_events_pass_bounded(
            calendar_window(),
            &BTreeMap::new(),
            || true,
            std::time::Duration::from_secs(30),
            |_| {},
        )
        .await;
    assert_eq!(stats.started, 1);
    assert_eq!(stats.completed, 0);
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.abandoned, 1);
    assert_eq!(stats.skipped, 2);
    assert_eq!(stats.peak_active, 1);
}

#[tokio::test(start_paused = true)]
async fn pass_stats_count_a_superseded_pass_as_skipped() {
    let router = pass_stats_accounts(
        3,
        FetchClass::Command,
        "command",
        std::time::Duration::from_secs(1),
        false,
    );
    let done = std::cell::Cell::new(0_usize);
    let stats = router
        .list_events_pass(
            calendar_window(),
            &BTreeMap::new(),
            || done.get() == 0,
            |_| done.set(done.get() + 1),
        )
        .await;
    assert_eq!(stats.started, 1);
    assert_eq!(stats.completed, 1);
    assert_eq!(stats.skipped, 2);
}

#[tokio::test(start_paused = true)]
async fn pass_stats_wrapper_returns_the_skipped_count() {
    let make = || {
        pass_stats_accounts(
            3,
            FetchClass::Command,
            "command",
            std::time::Duration::from_secs(1),
            false,
        )
    };
    let done = std::cell::Cell::new(0_usize);
    let stats = make()
        .list_events_pass(
            calendar_window(),
            &BTreeMap::new(),
            || done.get() == 0,
            |_| done.set(done.get() + 1),
        )
        .await;
    let done = std::cell::Cell::new(0_usize);
    let skipped = make()
        .list_events_each_while_bounded(
            calendar_window(),
            &BTreeMap::new(),
            || done.get() == 0,
            super::CALENDAR_PASS_DEADLINE,
            |_| done.set(done.get() + 1),
        )
        .await;
    assert_eq!(skipped, stats.skipped);
}

struct DropProbe {
    started: std::sync::atomic::AtomicUsize,
    dropped: std::sync::atomic::AtomicUsize,
}

struct HungFake {
    delay: std::time::Duration,
    probe: std::sync::Arc<DropProbe>,
}

impl CalendarBackend for HungFake {
    fn provider_id(&self) -> &'static str {
        "probe"
    }

    fn caps(&self) -> CalendarCaps {
        CalendarCaps::default()
    }

    fn list_events<'a>(
        &'a self,
        _from: chrono::NaiveDate,
        _to: chrono::NaiveDate,
        _sync_token: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<EventPage, CalendarError>> {
        Box::pin(async move {
            struct Guard(std::sync::Arc<DropProbe>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0
                        .dropped
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            self.probe
                .started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _guard = Guard(self.probe.clone());
            tokio::time::sleep(self.delay).await;
            EventPage::try_new(PageMode::Snapshot, vec![], vec![], "", &adm())
        })
    }
}

#[tokio::test(start_paused = true)]
async fn pass_stress_hung_command_account_does_not_delay_network_or_local_accounts() {
    let active = std::sync::Arc::new(ActiveFetches::default());
    let secs = std::time::Duration::from_secs;
    let mut accounts: Vec<TimedAccount> = vec![(
        "cmd".into(),
        FetchClass::Command,
        "command",
        secs(400),
        false,
        active.clone(),
    )];
    for index in 0..3 {
        accounts.push((
            format!("net-{index}"),
            FetchClass::Network,
            "ics-url",
            secs(1),
            false,
            active.clone(),
        ));
    }
    accounts.push((
        "local".into(),
        FetchClass::Local,
        "local",
        secs(2),
        false,
        active,
    ));
    let router = timed_router(accounts);
    let start = tokio::time::Instant::now();
    let mut completed: Vec<(String, tokio::time::Instant)> = Vec::new();
    let stats = router
        .list_events_pass(
            calendar_window(),
            &BTreeMap::new(),
            || true,
            |result| {
                completed.push((result.account, tokio::time::Instant::now()));
            },
        )
        .await;
    assert_eq!(completed.len(), 5);
    for (account, at) in &completed {
        let expected = match account.as_str() {
            "cmd" => secs(400),
            "local" => secs(2),
            _ => secs(1),
        };
        assert_eq!(at.duration_since(start), expected, "{account}");
    }
    assert_eq!(completed[4].0, "cmd");
    assert_eq!(stats.completed, 5);
    assert_eq!(stats.abandoned, 0);
}

#[tokio::test(start_paused = true)]
async fn pass_stress_repeated_passes_never_exceed_any_class_cap() {
    let network = std::sync::Arc::new(ActiveFetches::default());
    let command = std::sync::Arc::new(ActiveFetches::default());
    let local = std::sync::Arc::new(ActiveFetches::default());
    let delay = std::time::Duration::from_secs(1);
    let mut accounts: Vec<TimedAccount> = Vec::new();
    for index in 0..6 {
        accounts.push((
            format!("net-{index}"),
            FetchClass::Network,
            "ics-url",
            delay,
            false,
            network.clone(),
        ));
    }
    for index in 0..3 {
        accounts.push((
            format!("cmd-{index}"),
            FetchClass::Command,
            "command",
            delay,
            false,
            command.clone(),
        ));
        accounts.push((
            format!("local-{index}"),
            FetchClass::Local,
            "local",
            delay,
            false,
            local.clone(),
        ));
    }
    let router = timed_router(accounts);
    for pass in 0..3 {
        let mut delivered = 0_usize;
        let stats = router
            .list_events_pass(
                calendar_window(),
                &BTreeMap::new(),
                || true,
                |_| {
                    delivered += 1;
                },
            )
            .await;
        assert_eq!(delivered, 12, "pass {pass}");
        assert_eq!(stats.completed, 12, "pass {pass}");
        assert!(stats.peak_active <= 6, "pass {pass}: {}", stats.peak_active);
    }
    let load = |fetches: &ActiveFetches| fetches.max.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(load(&network), 4);
    assert_eq!(load(&command), 1);
    assert_eq!(load(&local), 1);
    for fetches in [&network, &command, &local] {
        assert_eq!(fetches.active.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn pass_stress_dropping_a_pass_cancels_in_flight_fetches_and_starts_no_more() {
    let probe = std::sync::Arc::new(DropProbe {
        started: std::sync::atomic::AtomicUsize::new(0),
        dropped: std::sync::atomic::AtomicUsize::new(0),
    });
    let router = CalendarRouter::from_test_backends(
        (0..6)
            .map(|index| {
                let backend: Box<dyn CalendarBackend> = Box::new(HungFake {
                    delay: std::time::Duration::from_secs(100),
                    probe: probe.clone(),
                });
                (format!("hung-{index}"), FetchClass::Network, backend)
            })
            .collect(),
    );
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        router.list_events_pass(calendar_window(), &BTreeMap::new(), || true, |_| {}),
    )
    .await;
    assert!(outcome.is_err(), "the pass must still be running at 5 s");
    let started = || probe.started.load(std::sync::atomic::Ordering::SeqCst);
    let dropped = || probe.dropped.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(started(), 4);
    assert_eq!(dropped(), 4);
    tokio::time::sleep(std::time::Duration::from_secs(1000)).await;
    assert_eq!(started(), 4);
    assert_eq!(dropped(), 4);
}

async fn wait_for_marker(path: &std::path::Path) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Ok(contents) = std::fs::read_to_string(path)
            && !contents.is_empty()
        {
            return contents;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "mixed-class command child did not start"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn dropping_a_mixed_class_pass_kills_command_children_and_siblings() {
    let fixture = tempfile::tempdir().unwrap();
    let marker = fixture.path().join("heartbeat");
    let command = command::CommandBackend::new(
        &CalendarAccount {
            name: "command".into(),
            provider: CalendarProviderKind::Command,
            command: vec![
                "sh".into(),
                "-c".into(),
                "(i=0; while :; do i=$((i+1)); printf '%s' \"$i\" > \"$1\"; sleep 0.05; done) & wait".into(),
                "sh".into(),
                marker.to_string_lossy().into_owned(),
            ],
            timeout_secs: 300,
            ..CalendarAccount::default()
        },
        adm(),
    );
    let probe = std::sync::Arc::new(DropProbe {
        started: std::sync::atomic::AtomicUsize::new(0),
        dropped: std::sync::atomic::AtomicUsize::new(0),
    });
    let router = CalendarRouter::from_test_backends(vec![
        (
            "network".into(),
            FetchClass::Network,
            Box::new(HungFake {
                delay: std::time::Duration::from_secs(100_000),
                probe: probe.clone(),
            }),
        ),
        ("command".into(), FetchClass::Command, Box::new(command)),
        (
            "local".into(),
            FetchClass::Local,
            Box::new(HungFake {
                delay: std::time::Duration::from_secs(100_000),
                probe: probe.clone(),
            }),
        ),
    ]);
    let tokens = BTreeMap::new();
    let mut pass = Box::pin(router.list_events_pass(calendar_window(), &tokens, || true, |_| {}));
    let heartbeat = tokio::select! {
        _ = &mut pass => panic!("the mixed-class pass must still be running"),
        heartbeat = wait_for_marker(&marker) => heartbeat,
    };
    assert_eq!(probe.started.load(std::sync::atomic::Ordering::SeqCst), 2);

    drop(pass);
    // Let the runner observe cancellation and kill the process group.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let settled = std::fs::read_to_string(&marker).unwrap();
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let next = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(next, settled, "the command child survived pass drop");
    }
    assert!(!heartbeat.is_empty());
}

#[test]
fn an_empty_config_builds_an_unconfigured_router() {
    let r = router(&CalendarConfig::default());
    assert!(!r.is_configured());
    let (from, to) = window();
    let out = block_on(r.list_events(from, to, &BTreeMap::new()));
    assert!(out.is_empty());
}

#[test]
fn caldav_reports_real_delta_support() {
    let cfg = CalendarConfig {
        accounts: vec![CalendarAccount {
            url: "https://dav.example.com/cal/".into(),
            ..account("dav", CalendarProviderKind::CalDav)
        }],
        ..CalendarConfig::default()
    };
    assert!(router(&cfg).is_configured());
    let b = caldav::CalDavBackend::new(
        &CalendarAccount {
            url: "https://dav.example.com/cal/".into(),
            ..account("dav", CalendarProviderKind::CalDav)
        },
        adm(),
    );
    assert_eq!(b.provider_id(), "caldav");
    // `sync-collection` gives tombstones, not just a conditional refetch — the
    // only provider here that populates `EventPage::deleted`.
    assert_eq!(b.caps(), CalendarCaps::default());

    // A missing url is a config problem, not a network one.
    let bare = caldav::CalDavBackend::new(&account("dav", CalendarProviderKind::CalDav), adm());
    let (from, to) = window();
    let err = block_on(bare.list_events(from, to, "")).unwrap_err();
    assert!(matches!(err, CalendarError::NotConfigured));
}

#[test]
fn caldav_query_uses_resolved_utc_half_open_window() {
    let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 15).unwrap();
    let window = thegn_core::calendar::CalendarWindow::new(
        day,
        day,
        thegn_core::calendar::Tz::Asia__Kolkata,
    )
    .unwrap();
    let xml = caldav::calendar_query_body(window);
    assert!(xml.contains(r#"<c:time-range start="20260114T183000Z" end="20260115T183000Z"/>"#));
    assert!(!xml.contains("235959Z"));
}

// --- caldav xml -------------------------------------------------------------

#[test]
fn a_multistatus_yields_events_and_its_sync_token() {
    let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav">
  <d:response>
    <d:href>/cal/e1.ics</d:href>
    <d:propstat><d:prop>
      <d:getetag>"abc"</d:getetag>
      <cal:calendar-data>BEGIN:VEVENT
UID:e1
SUMMARY:Standup
DTSTART:20260821T090000Z
END:VEVENT</cal:calendar-data>
    </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
  <d:sync-token>http://example.com/ns/sync/42</d:sync-token>
</d:multistatus>"#;
    let (responses, token) = caldav::parse_multistatus(xml).unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].href, "/cal/e1.ics");
    assert!(!responses[0].deleted);
    assert!(responses[0].ics.contains("UID:e1"));
    assert_eq!(token, "http://example.com/ns/sync/42");
}

#[test]
fn a_404_response_is_read_as_a_tombstone() {
    // How `sync-collection` reports a deletion — the href is all it carries.
    let xml = r#"<multistatus xmlns="DAV:">
  <response>
    <href>/cal/gone.ics</href>
    <status>HTTP/1.1 404 Not Found</status>
  </response>
  <sync-token>tok-2</sync-token>
</multistatus>"#;
    let (responses, token) = caldav::parse_multistatus(xml).unwrap();
    assert_eq!(responses.len(), 1);
    assert!(responses[0].deleted);
    assert_eq!(token, "tok-2");
    assert_eq!(caldav::uid_from_href("/cal/gone.ics"), "gone");
}

#[test]
fn namespace_prefixes_do_not_matter() {
    // Aliases are accepted by namespace URI, including the default namespace.
    for (decls, d, data_open, data_close) in [
        (
            "xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"",
            "D:",
            "C:calendar-data",
            "C:calendar-data",
        ),
        (
            "xmlns=\"DAV:\"",
            "",
            "calendar-data xmlns=\"urn:ietf:params:xml:ns:caldav\"",
            "calendar-data",
        ),
        (
            "xmlns:x=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"",
            "x:",
            "C:calendar-data",
            "C:calendar-data",
        ),
    ] {
        let xml = format!(
            "<multistatus {decls}><{d}response><{d}href>/cal/a.ics</{d}href><{d}propstat><{d}prop><{data_open}>BEGIN:VEVENT\nUID:a\nDTSTART:20260821T090000Z\nEND:VEVENT</{data_close}></{d}prop><{d}status>HTTP/1.1 200 OK</{d}status></{d}propstat></{d}response></multistatus>"
        );
        let (r, _) = caldav::parse_multistatus(&xml).unwrap();
        assert_eq!(r.len(), 1, "failed for {d}");
        assert_eq!(r[0].href, "/cal/a.ics");
    }
}

#[test]
fn xml_entities_in_calendar_data_are_unescaped() {
    // An `&` in a summary arrives as `&amp;`; leaving it escaped would show
    // "R&amp;D sync" in the agenda.
    let xml =
        "<multistatus xmlns=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><response><href>/c/a.ics</href><propstat><prop><C:calendar-data>               BEGIN:VEVENT
UID:a
SUMMARY:R&amp;D &lt;sync&gt;
DTSTART:20260821T090000Z
               END:VEVENT</C:calendar-data></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>";
    let (r, _) = caldav::parse_multistatus(xml).unwrap();
    assert!(r[0].ics.contains("R&D <sync>"), "got {}", r[0].ics);
}

#[test]
fn an_empty_or_malformed_multistatus_is_not_a_panic() {
    assert!(caldav::parse_multistatus("").is_err());
    assert!(caldav::parse_multistatus("not xml at all").is_err());
    // An unterminated element must not hang or index out of bounds.
    assert!(caldav::parse_multistatus("<response><href>/a").is_err());
    assert!(
        caldav::parse_multistatus(
            "<multistatus xmlns=\"DAV:\"><response></response></multistatus>"
        )
        .is_err()
    );
}

#[test]
fn uid_from_href_handles_the_shapes_servers_actually_send() {
    assert_eq!(caldav::uid_from_href("/cal/abc-123.ics"), "abc-123");
    assert_eq!(
        caldav::uid_from_href("https://dav.example.com/u/cal/abc.ics"),
        "abc"
    );
    // No extension, and a trailing slash.
    assert_eq!(caldav::uid_from_href("/cal/abc"), "abc");
    assert_eq!(caldav::uid_from_href("/cal/abc/"), "abc");
}

#[test]
fn every_event_is_stamped_with_its_source_and_color() {
    let t = Tmp::new("stamp");
    std::fs::write(t.0.join("a.ics"), ONE_EVENT).unwrap();
    let cfg = CalendarConfig {
        accounts: vec![CalendarAccount {
            path: t.0.display().to_string(),
            color: "amber".into(),
            ..account("work", CalendarProviderKind::Ics)
        }],
        ..CalendarConfig::default()
    };
    let r = router(&cfg);
    let (from, to) = window();
    let out = block_on(r.list_events(from, to, &BTreeMap::new()));
    assert_eq!(out.len(), 1);
    let page = out[0].result.as_ref().unwrap();
    // Identity is what makes ids globally unique across accounts.
    assert_eq!(page.events()[0].source.as_str(), "ics:work");
    assert_eq!(page.events()[0].id().as_str(), "ics:work/e1");
    assert_eq!(page.events()[0].color, Some(thegn_core::theme::Hue::Amber));
}

#[test]
fn one_failing_account_does_not_affect_another() {
    // THE reason results are per-account: a broken source must not be able to
    // discard a working one's data.
    let t = Tmp::new("mixed");
    std::fs::write(t.0.join("a.ics"), ONE_EVENT).unwrap();
    let cfg = CalendarConfig {
        accounts: vec![
            CalendarAccount {
                path: "/definitely/not/here.ics".into(),
                ..account("broken", CalendarProviderKind::Ics)
            },
            CalendarAccount {
                path: t.0.display().to_string(),
                ..account("good", CalendarProviderKind::Ics)
            },
        ],
        ..CalendarConfig::default()
    };
    let (from, to) = window();
    let out = block_on(router(&cfg).list_events(from, to, &BTreeMap::new()));
    assert_eq!(out.len(), 2);
    let broken = out
        .iter()
        .find(|result| result.account == "broken")
        .unwrap();
    assert!(broken.result.is_err());
    let good = out.iter().find(|result| result.account == "good").unwrap();
    assert_eq!(good.result.as_ref().unwrap().events().len(), 1);
}

// --- the command (plugin) backend -------------------------------------------

fn command_account(script: &str) -> CalendarAccount {
    CalendarAccount {
        command: vec!["sh".into(), "-c".into(), script.into()],
        ..account("plug", CalendarProviderKind::Command)
    }
}

fn run_plugin(script: &str) -> Result<EventPage, CalendarError> {
    let b = command::CommandBackend::new(&command_account(script), adm());
    let (from, to) = window();
    block_on(b.list_events(from, to, ""))
}

#[test]
fn a_four_field_event_is_a_complete_plugin_reply() {
    // The documented minimum a plugin has to emit.
    let page = run_plugin(
        r#"echo '{"method":"events","params":{"events":[{"uid":"1","title":"Standup","start":{"kind":"date","date":"2026-08-21"},"end":{"kind":"date","date":"2026-08-22"}}]}}'"#,
    )
    .unwrap();
    assert_eq!(page.events().len(), 1);
    assert_eq!(page.events()[0].title, "Standup");
}

#[test]
fn the_query_window_reaches_the_plugin_as_environment() {
    // The asymmetry that makes the surface writable in shell: env in, JSON out.
    let page = run_plugin(
        r#"echo "{\"method\":\"events\",\"params\":{\"sync_token\":\"$THEGN_CAL_FROM..$THEGN_CAL_TO\"}}""#,
    )
    .unwrap();
    assert_eq!(
        page.sync_token(),
        ics_url::stored_cursor("UTC", "2026-08-01..2026-08-31")
    );
}

#[tokio::test]
async fn changing_home_zone_sends_an_empty_cursor_to_a_command_plugin() {
    let tmp = Tmp::new("command-zone-cursor");
    let seen = tmp.0.join("seen-tokens");
    let script = format!(
        "echo \"$THEGN_CAL_SYNC_TOKEN\" >> '{}'; echo '{{\"method\":\"events\",\"params\":{{\"sync_token\":\"plugin-cursor\"}}}}'",
        seen.display()
    );
    let acct = command_account(&script);
    let (from, to) = window();
    let kolkata = AccountAdmission::isolated(
        AdmissionBudget::default(),
        thegn_core::calendar::Tz::Asia__Kolkata,
    );
    let first = command::CommandBackend::new(&acct, kolkata);
    let one = first.list_events(from, to, "").await.unwrap();
    assert_eq!(
        one.sync_token(),
        ics_url::stored_cursor("Asia/Kolkata", "plugin-cursor")
    );

    let los_angeles = AccountAdmission::isolated(
        AdmissionBudget::default(),
        thegn_core::calendar::Tz::America__Los_Angeles,
    );
    let second = command::CommandBackend::new(&acct, los_angeles);
    let two = second
        .list_events(from, to, one.sync_token())
        .await
        .unwrap();
    assert_eq!(
        two.sync_token(),
        ics_url::stored_cursor("America/Los_Angeles", "plugin-cursor")
    );
    assert_eq!(std::fs::read_to_string(seen).unwrap(), "\n\n");
}

#[test]
fn several_event_messages_accumulate() {
    let page = run_plugin(
        r#"echo '{"method":"events","params":{"events":[{"uid":"1","title":"A","start":{"kind":"date","date":"2026-08-21"},"end":{"kind":"date","date":"2026-08-22"}}]}}'
           echo '{"method":"events","params":{"events":[{"uid":"2","title":"B","start":{"kind":"date","date":"2026-08-22"},"end":{"kind":"date","date":"2026-08-23"}}],"sync_token":"t2"}}'"#,
    )
    .unwrap();
    assert_eq!(page.events().len(), 2, "pages accumulate");
    assert_eq!(
        page.sync_token(),
        ics_url::stored_cursor("UTC", "t2"),
        "the last token wins"
    );
}

#[test]
fn a_manifest_asking_for_an_ungranted_capability_fails_the_run() {
    let err = run_plugin(
        r#"echo '{"method":"manifest","params":{"id":"p","name":"p","version":"1","api":"0.1.0","capabilities":["run:khal","network:evil.example.com"],"contributions":[]}}'
           echo '{"method":"events","params":{"events":[]}}'"#,
    )
    .unwrap_err();
    assert!(matches!(err, CalendarError::Api(_)), "got {err:?}");
}

#[test]
fn a_plugin_speaking_a_future_api_major_is_rejected() {
    let err = run_plugin(
        r#"echo '{"method":"manifest","params":{"id":"p","name":"p","version":"1","api":"9.0.0","capabilities":[],"contributions":[]}}'"#,
    )
    .unwrap_err();
    assert!(matches!(err, CalendarError::Api(_)), "got {err:?}");
}

#[test]
fn a_plugin_that_fails_reports_its_stderr() {
    let err = run_plugin("echo 'khal not found' >&2; exit 1").unwrap_err();
    assert!(
        err.to_string().contains("khal not found"),
        "the reason must survive: {err}"
    );
    assert!(!err.is_transient(), "a broken plugin is not a network blip");
}

#[test]
fn a_plugin_timeout_is_transient_so_the_cache_survives() {
    let b = command::CommandBackend::new(
        &CalendarAccount {
            timeout_secs: 1,
            ..command_account("sleep 30")
        },
        adm(),
    );
    let err = block_on(b.list_events(
        chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
        chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap(),
        "",
    ))
    .unwrap_err();
    assert!(err.is_transient(), "a hang should be retried, not surfaced");
}

#[test]
fn an_unconfigured_command_account_is_not_configured() {
    let b = command::CommandBackend::new(&account("p", CalendarProviderKind::Command), adm());
    let err = block_on(b.list_events(
        chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
        chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap(),
        "",
    ))
    .unwrap_err();
    assert!(matches!(err, CalendarError::NotConfigured));
}

#[test]
fn an_ics_url_account_with_no_url_is_not_configured() {
    let b = ics_url::IcsUrlBackend::new(&account("u", CalendarProviderKind::IcsUrl), adm());
    let err = block_on(b.list_events(
        chrono::NaiveDate::from_ymd_opt(2026, 8, 1).unwrap(),
        chrono::NaiveDate::from_ymd_opt(2026, 8, 31).unwrap(),
        "",
    ))
    .unwrap_err();
    assert!(matches!(err, CalendarError::NotConfigured));
    // ETag conditional fetching is the incremental story for subscribed URLs.
    assert_eq!(b.caps(), CalendarCaps::default());
}

#[test]
fn webcal_urls_are_fetched_over_https() {
    // `webcal://` only tells the OS to hand the link to a calendar app; over the
    // wire it is an ordinary GET.
    let b = ics_url::IcsUrlBackend::new(
        &CalendarAccount {
            url: "webcal://example.com/c.ics".into(),
            ..account("u", CalendarProviderKind::IcsUrl)
        },
        adm(),
    );
    assert_eq!(b.provider_id(), "ics_url");
}

// --- admission budget --------------------------------------------------------

fn budget_of(n: usize) -> AccountAdmission {
    AccountAdmission::isolated(
        AdmissionBudget::new(n).unwrap(),
        thegn_core::calendar::Tz::UTC,
    )
}

fn ics_feed(n: usize) -> String {
    let mut s = String::from("BEGIN:VCALENDAR\r\n");
    for i in 0..n {
        writeln!(
            s,
            "BEGIN:VEVENT\r\nUID:e{i}\r\nSUMMARY:E{i}\r\nDTSTART:20260821T090000Z\r\nEND:VEVENT\r"
        )
        .expect("writing to String cannot fail");
    }
    s.push_str("END:VCALENDAR\r\n");
    s
}

fn is_admission(e: &CalendarError, limit: thegn_core::calendar::AdmissionLimit) -> bool {
    matches!(e, CalendarError::Admission(a) if a.limit == limit)
}

#[test]
fn a_local_file_over_max_events_is_refused_whole() {
    use thegn_core::calendar::AdmissionLimit;
    let t = Tmp::new("adm-file");
    let f = t.0.join("cal.ics");
    std::fs::write(&f, ics_feed(3)).unwrap();
    let acct = CalendarAccount {
        path: f.display().to_string(),
        ..account("t", CalendarProviderKind::Ics)
    };
    let (from, to) = window();
    let err =
        block_on(ics::IcsBackend::new(&acct, budget_of(2)).list_events(from, to, "")).unwrap_err();
    assert!(
        is_admission(&err, AdmissionLimit::AccountRecords),
        "{err:?}"
    );
    assert!(!err.is_transient());
    let page =
        block_on(ics::IcsBackend::new(&acct, budget_of(3)).list_events(from, to, "")).unwrap();
    assert_eq!(page.events().len(), 3);
}

#[test]
fn a_vdir_over_max_events_is_refused_not_truncated() {
    use thegn_core::calendar::AdmissionLimit;
    let t = Tmp::new("adm-vdir");
    for i in 0..3 {
        std::fs::write(
            t.0.join(format!("{i}.ics")),
            ics_feed(1).replace("e0", &format!("f{i}")),
        )
        .unwrap();
    }
    let acct = CalendarAccount {
        path: t.0.display().to_string(),
        ..account("t", CalendarProviderKind::Ics)
    };
    let (from, to) = window();
    let err =
        block_on(ics::IcsBackend::new(&acct, budget_of(2)).list_events(from, to, "")).unwrap_err();
    assert!(
        is_admission(&err, AdmissionLimit::AccountRecords),
        "{err:?}"
    );
}

#[test]
fn an_oversized_local_file_is_refused_before_it_is_read() {
    use thegn_core::calendar::AdmissionLimit;
    let t = Tmp::new("adm-big");
    let f = t.0.join("big.ics");
    let file = std::fs::File::create(&f).unwrap();
    // Sparse: the size is declared without writing 32 MiB.
    file.set_len(thegn_core::calendar::admission::MAX_SOURCE_DOCUMENT_BYTES as u64 + 1)
        .unwrap();
    let (from, to) = window();
    let err =
        block_on(ics_backend(&f.display().to_string()).list_events(from, to, "")).unwrap_err();
    assert!(is_admission(&err, AdmissionLimit::DocumentBytes), "{err:?}");
}

#[test]
fn a_page_owns_its_reservation_until_dropped() {
    let t = Tmp::new("adm-lease");
    let f = t.0.join("cal.ics");
    std::fs::write(&f, ics_feed(3)).unwrap();
    let pool = AdmissionPool::new(100, 64 << 20);
    let acct = CalendarAccount {
        path: f.display().to_string(),
        ..account("t", CalendarProviderKind::Ics)
    };
    let backend = ics::IcsBackend::new(
        &acct,
        AccountAdmission::new(
            AdmissionBudget::default(),
            pool.clone(),
            thegn_core::calendar::Tz::UTC,
        ),
    );
    let (from, to) = window();
    let page = block_on(backend.list_events(from, to, "")).unwrap();
    // The transient file reservation is gone; the retained events are held.
    let (records, bytes) = pool.in_use();
    assert_eq!(records, 3);
    assert_eq!((records, bytes), page.reserved());
    assert!(bytes > 0 && bytes < 1 << 20, "{bytes}");
    drop(page);
    assert_eq!(pool.in_use(), (0, 0));
}

fn two_local_accounts(t: &Tmp) -> CalendarConfig {
    std::fs::write(t.0.join("a.ics"), ics_feed(1)).unwrap();
    std::fs::write(t.0.join("b.ics"), ics_feed(1)).unwrap();
    CalendarConfig {
        accounts: vec![
            CalendarAccount {
                path: t.0.join("a.ics").display().to_string(),
                ..account("a", CalendarProviderKind::Ics)
            },
            CalendarAccount {
                path: t.0.join("b.ics").display().to_string(),
                ..account("b", CalendarProviderKind::Ics)
            },
        ],
        ..CalendarConfig::default()
    }
}

#[test]
fn applying_each_page_before_the_next_fetch_prevents_starvation() {
    use thegn_core::calendar::AdmissionLimit;
    // A pool with room for exactly one record: two accounts can only both
    // succeed if the first page's lease is released before the second fetch.
    let t = Tmp::new("adm-each");
    let cfg = two_local_accounts(&t);
    let pool = AdmissionPool::new(1, 64 << 20);
    let r = CalendarRouter::from_config_with_pool(&cfg, pool.clone());
    let (from, to) = window();
    let range =
        thegn_core::calendar::CalendarWindow::new(from, to, thegn_core::calendar::Tz::UTC).unwrap();
    let mut ok = 0;
    block_on(r.list_events_each(range, &BTreeMap::new(), |res| {
        assert!(res.result.is_ok(), "{:?}", res.result.err());
        ok += 1;
    }));
    assert_eq!(ok, 2);
    assert_eq!(pool.in_use(), (0, 0));

    // Holding every page (the collecting form) keeps the first lease alive, so
    // the second account is refused — typed, immediate, never a wait.
    let out = block_on(r.list_events(from, to, &BTreeMap::new()));
    assert!(out[0].result.is_ok());
    let err = out[1].result.as_ref().unwrap_err();
    assert!(is_admission(err, AdmissionLimit::GlobalRecords), "{err:?}");
    drop(out);
    assert_eq!(pool.in_use(), (0, 0));
}

#[test]
fn the_router_forwards_the_configured_budget_and_charges_stamps() {
    use thegn_core::calendar::AdmissionLimit;
    let t = Tmp::new("adm-router");
    std::fs::write(t.0.join("a.ics"), ics_feed(3)).unwrap();
    let mut cfg = CalendarConfig {
        accounts: vec![CalendarAccount {
            path: t.0.join("a.ics").display().to_string(),
            ..account("work", CalendarProviderKind::Ics)
        }],
        max_events: 2,
        ..CalendarConfig::default()
    };
    let (from, to) = window();
    let out = block_on(router(&cfg).list_events(from, to, &BTreeMap::new()));
    let err = out[0].result.as_ref().unwrap_err();
    assert!(is_admission(err, AdmissionLimit::AccountRecords), "{err:?}");

    cfg.max_events = 3;
    let out = block_on(router(&cfg).list_events(from, to, &BTreeMap::new()));
    let page = out[0].result.as_ref().unwrap();
    let unstamped = {
        let direct = ics::IcsBackend::new(&cfg.accounts[0], adm());
        block_on(direct.list_events(from, to, ""))
            .unwrap()
            .reserved()
            .1
    };
    assert_eq!(page.reserved().1, unstamped + 3 * "ics:work".len());
}

async fn serve_fixed(
    status: axum::http::StatusCode,
    content_type: &'static str,
    body: String,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use axum::response::IntoResponse;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = hits.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(axum::routing::any(move || {
                let body = body.clone();
                let seen = seen.clone();
                async move {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (status, [("content-type", content_type)], body).into_response()
                }
            })),
        )
        .await
        .unwrap();
    });
    (address, hits, server)
}

async fn serve_caldav_delta_then_snapshot(
    delta: String,
    snapshot: String,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::body::to_bytes;
    use axum::extract::Request;
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_requests = requests.clone();
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let seen_count = count.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(axum::routing::any(move |request: Request| {
                let requests = seen_requests.clone();
                let count = seen_count.clone();
                let delta = delta.clone();
                let snapshot = snapshot.clone();
                async move {
                    let method = request.method().to_string();
                    let body = to_bytes(request.into_body(), 1 << 20).await.unwrap();
                    requests
                        .lock()
                        .unwrap()
                        .push((method, String::from_utf8(body.to_vec()).unwrap()));
                    let response_body = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        delta
                    } else {
                        snapshot
                    };
                    (
                        axum::http::StatusCode::MULTI_STATUS,
                        [("content-type", "application/xml")],
                        response_body,
                    )
                        .into_response()
                }
            })),
        )
        .await
        .unwrap();
    });
    (address, requests, server)
}

#[tokio::test]
async fn a_remote_feed_over_the_budget_never_advances_its_etag() {
    use thegn_core::calendar::AdmissionLimit;
    let (address, _hits, server) =
        serve_fixed(axum::http::StatusCode::OK, "text/calendar", ics_feed(50)).await;
    let acct = CalendarAccount {
        url: format!("http://{address}/feed.ics"),
        allow_private_network: true,
        ..account("u", CalendarProviderKind::IcsUrl)
    };
    let pool = AdmissionPool::new(1_000, 128 << 20);
    let b = ics_url::IcsUrlBackend::new(
        &acct,
        AccountAdmission::new(
            AdmissionBudget::new(10).unwrap(),
            pool.clone(),
            thegn_core::calendar::Tz::UTC,
        ),
    );
    let (from, to) = window();
    let err = b.list_events(from, to, "").await.unwrap_err();
    assert!(
        is_admission(&err, AdmissionLimit::AccountRecords),
        "{err:?}"
    );
    // Refusal released the body and every partial reservation.
    assert_eq!(pool.in_use(), (0, 0));

    let b = ics_url::IcsUrlBackend::new(
        &acct,
        AccountAdmission::new(
            AdmissionBudget::new(50).unwrap(),
            pool.clone(),
            thegn_core::calendar::Tz::UTC,
        ),
    );
    let page = b.list_events(from, to, "").await.unwrap();
    assert_eq!(page.events().len(), 50);
    // Only the retained page is held — the 32 MiB body reservation is gone.
    assert_eq!(pool.in_use(), page.reserved());
    assert!(page.reserved().1 < 1 << 20);
    drop(page);
    assert_eq!(pool.in_use(), (0, 0));
    server.abort();
}

#[tokio::test]
async fn a_structurally_failed_remote_ics_feed_is_not_a_snapshot() {
    let truncated = ics_feed(2).replace(
        "END:VCALENDAR\r\n",
        "BEGIN:VEVENT\r\nUID:cut\r\nDTSTART:20260821T090000Z\r\n",
    );
    let mismatched = ics_feed(2).replace("END:VEVENT\r\n", "END:VTODO\r\n");
    let (from, to) = window();

    for body in [truncated, mismatched] {
        let (address, _hits, server) =
            serve_fixed(axum::http::StatusCode::OK, "text/calendar", body).await;
        let backend = ics_url::IcsUrlBackend::new(
            &CalendarAccount {
                url: format!("http://{address}/feed.ics"),
                allow_private_network: true,
                ..account("r", CalendarProviderKind::IcsUrl)
            },
            adm(),
        );
        let error = backend.list_events(from, to, "").await.unwrap_err();
        assert!(matches!(error, CalendarError::Parse(_)), "{error:?}");
        server.abort();
    }

    let (address, _hits, server) =
        serve_fixed(axum::http::StatusCode::OK, "text/calendar", ics_feed(2)).await;
    let backend = ics_url::IcsUrlBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/feed.ics"),
            allow_private_network: true,
            ..account("r", CalendarProviderKind::IcsUrl)
        },
        adm(),
    );
    let page = backend.list_events(from, to, "").await.unwrap();
    assert_eq!(page.events().len(), 2);
    server.abort();
}

// THE-470 regression lock: expected to pass on main.
#[tokio::test]
async fn transp_ics_url_feed_round_trips_free_and_busy() {
    let body = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:free\r\n",
        "DTSTART:20260821T090000Z\r\n",
        "DTEND:20260821T093000Z\r\n",
        "TRANSP:TRANSPARENT\r\n",
        "END:VEVENT\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:busy\r\n",
        "DTSTART:20260821T090000Z\r\n",
        "DTEND:20260821T093000Z\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n",
    );
    let (address, _hits, server) =
        serve_fixed(axum::http::StatusCode::OK, "text/calendar", body.to_owned()).await;
    let backend = ics_url::IcsUrlBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/feed.ics"),
            allow_private_network: true,
            ..account("transp", CalendarProviderKind::IcsUrl)
        },
        adm(),
    );
    let (from, to) = window();
    let page = backend.list_events(from, to, "").await.unwrap();
    let events = page.events();
    let free = events.iter().find(|event| event.uid == "free").unwrap();
    assert_eq!(free.busy, thegn_core::calendar::Busy::Free);
    let busy = events.iter().find(|event| event.uid == "busy").unwrap();
    assert_eq!(busy.busy, thegn_core::calendar::Busy::Busy);
    server.abort();
}

// THE-470 regression lock: expected to pass on main.
#[tokio::test]
async fn transp_caldav_report_round_trips_free_and_busy() {
    let resource = |href: &str, uid: &str, transp: Option<&str>| {
        let transp_line = transp.map_or_else(String::new, |value| format!("TRANSP:{value}\r\n"));
        let calendar = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTART:20260821T090000Z\r\nDTEND:20260821T093000Z\r\n{transp_line}END:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        format!(
            "<d:response><d:href>{href}</d:href><d:propstat><d:prop><c:calendar-data>{calendar}</c:calendar-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
        )
    };
    let resources = [
        resource("/cal/free.ics", "free", Some("TRANSPARENT")),
        resource("/cal/opaque.ics", "opaque", Some("OPAQUE")),
        resource("/cal/absent.ics", "absent", None),
        resource("/cal/lower.ics", "lower", Some(" transparent ")),
        resource("/cal/bad.ics", "bad", Some("MAYBE")),
    ]
    .join("");
    let body = format!(
        "<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">{resources}</d:multistatus>"
    );
    let (address, _hits, server) = serve_fixed(
        axum::http::StatusCode::MULTI_STATUS,
        "application/xml",
        body,
    )
    .await;
    let backend = caldav::CalDavBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/report"),
            allow_private_network: true,
            ..account("transp", CalendarProviderKind::CalDav)
        },
        adm(),
    );
    let page = backend
        .list_events(window().0, window().1, "")
        .await
        .unwrap();
    for uid in ["free", "opaque", "absent", "lower", "bad"] {
        assert!(
            page.events().iter().any(|event| event.uid == uid),
            "CalDAV event {uid} should remain listed"
        );
    }
    for uid in ["free", "lower"] {
        let event = page.events().iter().find(|event| event.uid == uid).unwrap();
        assert_eq!(event.busy, thegn_core::calendar::Busy::Free, "{uid}");
    }
    for uid in ["opaque", "absent", "bad"] {
        let event = page.events().iter().find(|event| event.uid == uid).unwrap();
        assert_eq!(event.busy, thegn_core::calendar::Busy::Busy, "{uid}");
    }
    let diagnostics = page.diagnostics();
    assert_eq!(
        diagnostics.total(),
        1,
        "only invalid TRANSP should be reported; diagnostics total={}",
        diagnostics.total()
    );
    server.abort();
}

// THE-470 regression lock: expected to pass on main.
#[tokio::test]
async fn transp_caldav_override_carries_its_own_transparency() {
    let calendar = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:series\r\n",
        "DTSTART:20260810T090000Z\r\n",
        "DTEND:20260810T093000Z\r\n",
        "RRULE:FREQ=DAILY;COUNT=3\r\n",
        "END:VEVENT\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:series\r\n",
        "RECURRENCE-ID:20260811T090000Z\r\n",
        "DTSTART:20260811T090000Z\r\n",
        "DTEND:20260811T093000Z\r\n",
        "TRANSP:TRANSPARENT\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n",
    );
    let body = format!(
        "<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><d:response><d:href>/cal/series.ics</d:href><d:propstat><d:prop><c:calendar-data>{calendar}</c:calendar-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"
    );
    let (address, _hits, server) = serve_fixed(
        axum::http::StatusCode::MULTI_STATUS,
        "application/xml",
        body,
    )
    .await;
    let backend = caldav::CalDavBackend::new(
        &CalendarAccount {
            url: format!("http://{address}/report"),
            allow_private_network: true,
            ..account("transp-override", CalendarProviderKind::CalDav)
        },
        adm(),
    );
    let page = backend
        .list_events(window().0, window().1, "")
        .await
        .unwrap();
    let override_event = page
        .events()
        .iter()
        .find(|event| event.recurrence_id.is_some())
        .unwrap();
    assert_eq!(override_event.busy, thegn_core::calendar::Busy::Free);
    let master = page
        .events()
        .iter()
        .find(|event| event.recurrence_id.is_none())
        .unwrap();
    assert_eq!(master.busy, thegn_core::calendar::Busy::Busy);
    server.abort();
}

#[tokio::test]
async fn a_saturated_global_budget_refuses_before_any_request() {
    let (address, hits, server) =
        serve_fixed(axum::http::StatusCode::OK, "text/calendar", ics_feed(1)).await;
    // Less room than one transport body: the fetch must not even be sent.
    let pool = AdmissionPool::new(1_000, 1 << 20);
    for provider in [CalendarProviderKind::IcsUrl, CalendarProviderKind::CalDav] {
        let acct = CalendarAccount {
            url: format!("http://{address}/x"),
            allow_private_network: true,
            ..account("r", provider)
        };
        let admission = AccountAdmission::new(
            AdmissionBudget::default(),
            pool.clone(),
            thegn_core::calendar::Tz::UTC,
        );
        let backend: Box<dyn CalendarBackend> = match provider {
            CalendarProviderKind::IcsUrl => Box::new(ics_url::IcsUrlBackend::new(&acct, admission)),
            _ => Box::new(caldav::CalDavBackend::new(&acct, admission)),
        };
        let (from, to) = window();
        let err = backend.list_events(from, to, "").await.unwrap_err();
        match err {
            CalendarError::Admission(a) => assert!(a.is_contention()),
            other => panic!("expected a contention refusal, got {other:?}"),
        }
    }
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(pool.in_use(), (0, 0));
    server.abort();
}

fn multistatus(events: usize, deletions: usize) -> String {
    let mut s =
        String::from("<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">");
    for i in 0..events {
        write!(
            s,
            "<d:response><d:href>/cal/e{i}.ics</d:href><d:propstat><d:prop><c:calendar-data>{}</c:calendar-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
            ics_feed(1).replace("e0", &format!("e{i}"))
        )
        .expect("writing to String cannot fail");
    }
    for i in 0..deletions {
        write!(
            s,
            "<d:response><d:href>/cal/gone{i}.ics</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>"
        )
        .expect("writing to String cannot fail");
    }
    s.push_str("<d:sync-token>tok-next</d:sync-token></d:multistatus>");
    s
}

#[tokio::test]
async fn caldav_over_budget_delta_falls_back_to_one_snapshot_query() {
    let zone = thegn_core::calendar::Tz::UTC;
    // A real calendar-query contains current resources, never delta tombstones.
    // The first response proves deletions make the sync delta exceed its budget;
    // the fallback snapshot is the authoritative current state.
    let (address, requests, server) = serve_caldav_delta_then_snapshot(
        multistatus(2, 3),
        multistatus(2, 0).replace("<d:sync-token>tok-next</d:sync-token>", ""),
    )
    .await;
    let acct = CalendarAccount {
        url: format!("http://{address}/cal/"),
        allow_private_network: true,
        ..account("dav", CalendarProviderKind::CalDav)
    };
    let (from, to) = window();
    let backend = caldav::CalDavBackend::new(
        &acct,
        AccountAdmission::isolated(AdmissionBudget::new(4).unwrap(), zone),
    );
    let cursor = backend.stored_cursor_for_test("tok-prev");
    let page = backend.list_events(from, to, &cursor).await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, "REPORT");
    assert!(requests[0].1.contains("<d:sync-collection"));
    assert!(
        requests[0]
            .1
            .contains("<d:sync-token>tok-prev</d:sync-token>")
    );
    assert_eq!(requests[1].0, "REPORT");
    assert!(requests[1].1.contains("<c:calendar-query"));
    assert_eq!(page.mode(), PageMode::Snapshot);
    assert_eq!(page.events().len(), 2);
    assert!(page.deleted().is_empty());
    assert!(page.sync_token().is_empty());
    drop(requests);
    server.abort();
}

#[tokio::test]
async fn caldav_many_deletions_trigger_snapshot_fallback() {
    let zone = thegn_core::calendar::Tz::UTC;
    let (address, requests, server) = serve_caldav_delta_then_snapshot(
        multistatus(0, 5_000),
        multistatus(0, 0).replace("<d:sync-token>tok-next</d:sync-token>", ""),
    )
    .await;
    let acct = CalendarAccount {
        url: format!("http://{address}/cal/"),
        allow_private_network: true,
        ..account("dav", CalendarProviderKind::CalDav)
    };
    let (from, to) = window();
    let backend = caldav::CalDavBackend::new(
        &acct,
        AccountAdmission::isolated(AdmissionBudget::new(100).unwrap(), zone),
    );
    let cursor = backend.stored_cursor_for_test("tok-prev");
    let page = backend.list_events(from, to, &cursor).await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0, "REPORT");
    assert!(requests[0].1.contains("<d:sync-collection"));
    assert!(
        requests[0]
            .1
            .contains("<d:sync-token>tok-prev</d:sync-token>")
    );
    assert_eq!(requests[1].0, "REPORT");
    assert!(requests[1].1.contains("<c:calendar-query"));
    assert_eq!(page.mode(), PageMode::Snapshot);
    assert!(page.deleted().is_empty());
    drop(requests);
    server.abort();
}

#[test]
fn caldav_calendar_data_is_unescaped_exactly_once() {
    let xml = "<multistatus xmlns=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><response><href>/a.ics</href><propstat><prop><c:calendar-data>SUMMARY:a &amp;lt; b</c:calendar-data></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>";
    let (r, _) = caldav::parse_multistatus(xml).unwrap();
    assert_eq!(r[0].ics, "SUMMARY:a &lt; b");
}

fn plugin_with(budget: usize, script: &str) -> Result<EventPage, CalendarError> {
    let b = command::CommandBackend::new(&command_account(script), budget_of(budget));
    let (from, to) = window();
    block_on(b.list_events(from, to, ""))
}

const PLUGIN_EVENT: &str = r#"{"uid":"x","title":"T","start":{"kind":"date","date":"2026-08-21"},"end":{"kind":"date","date":"2026-08-22"}}"#;

#[test]
fn a_huge_plugin_stream_is_refused_at_the_budget() {
    use thegn_core::calendar::AdmissionLimit;
    let line =
        format!(r#"{{"method":"events","params":{{"events":[{PLUGIN_EVENT},{PLUGIN_EVENT}]}}}}"#);
    // 10 000 lines × 2 events; the plugin still exits cleanly because the
    // pipe is drained after refusal.
    let script = format!("yes '{line}' | head -n 10000");
    let err = plugin_with(10, &script).unwrap_err();
    assert!(
        is_admission(&err, AdmissionLimit::AccountRecords),
        "{err:?}"
    );
    let page = plugin_with(20, &format!("yes '{line}' | head -n 10")).unwrap();
    assert_eq!(page.events().len(), 20);
}

#[test]
fn plugin_deletions_count_against_the_budget() {
    use thegn_core::calendar::AdmissionLimit;
    let err = plugin_with(
        2,
        r#"echo '{"method":"events","params":{"deleted":["a","b","c"],"sync_token":"t"}}'"#,
    )
    .unwrap_err();
    assert!(
        is_admission(&err, AdmissionLimit::AccountRecords),
        "{err:?}"
    );
}

#[test]
fn the_plugin_sees_the_real_budget() {
    let page = plugin_with(
        7,
        r#"echo "{\"method\":\"events\",\"params\":{\"sync_token\":\"$THEGN_CAL_MAX_EVENTS\"}}""#,
    )
    .unwrap();
    assert_eq!(page.sync_token(), ics_url::stored_cursor("UTC", "7"));
}

#[test]
fn a_truncated_plugin_run_is_an_error_not_a_partial_page() {
    use thegn_core::calendar::AdmissionLimit;
    let script = format!(
        "yes '{{\"method\":\"log\",\"params\":{{}}}}' | head -n {}",
        crate::plugin::proc::MAX_LINES + 1
    );
    let err = plugin_with(10, &script).unwrap_err();
    assert!(is_admission(&err, AdmissionLimit::Messages), "{err:?}");
}

#[test]
fn a_malformed_plugin_page_fails_the_whole_run() {
    // A bad element in a later page must not publish the earlier pages as if
    // they were the whole calendar.
    let good = format!(r#"{{"method":"events","params":{{"events":[{PLUGIN_EVENT}]}}}}"#);
    let bad =
        format!(r#"{{"method":"events","params":{{"events":[{PLUGIN_EVENT},{{"bogus":1}}]}}}}"#);
    let err = plugin_with(10, &format!("echo '{good}'; echo '{bad}'")).unwrap_err();
    assert!(matches!(err, CalendarError::Parse(_)), "{err:?}");
    // A non-string deletion is malformed too, not silently dropped.
    let err = plugin_with(
        10,
        r#"echo '{"method":"events","params":{"deleted":["a",7]}}'"#,
    )
    .unwrap_err();
    assert!(matches!(err, CalendarError::Parse(_)), "{err:?}");
    // The error never quotes plugin data.
    let err = plugin_with(
        10,
        r#"echo '{"method":"events","params":{"events":[{"uid":"secret-value"}]}}'"#,
    )
    .unwrap_err();
    assert!(!err.to_string().contains("secret-value"), "{err}");
}

#[test]
fn a_line_of_tiny_elements_is_refused_without_building_them_all() {
    use thegn_core::calendar::AdmissionLimit;
    // ~1 MiB of `{}` elements: decoded one at a time, so the first bad one
    // ends the run (no intermediate tree of 100k+ values)…
    // (Generated in the shell: a script argument over 128 KiB can't be exec'd.)
    let script = r#"printf '{"method":"events","params":{"events":['
        yes '{},' | head -n 150000 | tr -d '\n'
        printf '{}]}}\n'"#;
    let err = plugin_with(10, script).unwrap_err();
    assert!(matches!(err, CalendarError::Parse(_)), "{err:?}");
    // …and valid-but-too-many elements stop at the budget.
    let events = [PLUGIN_EVENT; 50].join(",");
    let script = format!(r#"echo '{{"method":"events","params":{{"events":[{events}]}}}}'"#);
    let err = plugin_with(10, &script).unwrap_err();
    assert!(
        is_admission(&err, AdmissionLimit::AccountRecords),
        "{err:?}"
    );
    // Exactly at the budget is fine, including the end-of-array probe.
    let events = [PLUGIN_EVENT; 10].join(",");
    let script = format!(r#"echo '{{"method":"events","params":{{"events":[{events}]}}}}'"#);
    assert_eq!(plugin_with(10, &script).unwrap().events().len(), 10);
}

#[test]
fn an_over_budget_plugin_delta_falls_back_to_a_full_fetch() {
    // With a token the plugin replies with a delta too big for the budget;
    // without one, a small snapshot. The account must not be wedged on the
    // delta forever.
    let script = format!(
        r#"if [ -n "$THEGN_CAL_SYNC_TOKEN" ]; then
             echo '{{"method":"events","params":{{"deleted":["a","b","c","d","e"],"sync_token":"t2"}}}}'
           else
             echo '{{"method":"events","params":{{"events":[{PLUGIN_EVENT}],"sync_token":"full"}}}}'
           fi"#
    );
    let b = command::CommandBackend::new(&command_account(&script), budget_of(3));
    let (from, to) = window();
    let page = block_on(b.list_events(from, to, &ics_url::stored_cursor("UTC", "t1"))).unwrap();
    assert_eq!(page.events().len(), 1);
    assert!(page.deleted().is_empty());
    assert_eq!(page.sync_token(), ics_url::stored_cursor("UTC", "full"));
    assert_eq!(page.mode(), PageMode::Snapshot);
}

#[tokio::test]
async fn an_over_budget_caldav_delta_falls_back_to_a_full_fetch() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};
    // First REPORT (sync-collection) returns a bulk delete bigger than the
    // budget; the fallback calendar-query returns the small current state.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(axum::routing::any(move || {
                let seen = seen.clone();
                async move {
                    let body = if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                        multistatus(0, 50)
                    } else {
                        multistatus(2, 0).replace("<d:sync-token>tok-next</d:sync-token>", "")
                    };
                    (
                        axum::http::StatusCode::MULTI_STATUS,
                        [("content-type", "application/xml")],
                        body,
                    )
                        .into_response()
                }
            })),
        )
        .await
        .unwrap();
    });
    let acct = CalendarAccount {
        url: format!("http://{address}/cal/"),
        allow_private_network: true,
        ..account("dav", CalendarProviderKind::CalDav)
    };
    let pool = AdmissionPool::new(1_000, 128 << 20);
    let backend = caldav::CalDavBackend::new(
        &acct,
        AccountAdmission::new(
            AdmissionBudget::new(10).unwrap(),
            pool.clone(),
            thegn_core::calendar::Tz::UTC,
        ),
    );
    let (from, to) = window();
    let page = backend
        .list_events(from, to, &caldav::scope_token(&[], "UTC", "tok-prev"))
        .await
        .unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "exactly one fallback REPORT"
    );
    assert_eq!(page.events().len(), 2);
    // A full fetch: no cursor, so the host replaces the cache wholesale.
    assert!(page.sync_token().is_empty());
    // Only the page is held: the refused delta and both bodies are released.
    assert_eq!(pool.in_use(), page.reserved());
    drop(page);
    assert_eq!(pool.in_use(), (0, 0));
    server.abort();
}

#[tokio::test]
async fn caldav_token_recovery_releases_every_reservation() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(axum::routing::any(move || {
                let seen = seen.clone();
                async move {
                    if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (axum::http::StatusCode::CONFLICT, "").into_response();
                    }
                    (
                        axum::http::StatusCode::MULTI_STATUS,
                        [("content-type", "application/xml")],
                        multistatus(3, 0),
                    )
                        .into_response()
                }
            })),
        )
        .await
        .unwrap();
    });
    let acct = CalendarAccount {
        url: format!("http://{address}/cal/"),
        allow_private_network: true,
        ..account("dav", CalendarProviderKind::CalDav)
    };
    let pool = AdmissionPool::new(1_000, 128 << 20);
    let backend = caldav::CalDavBackend::new(
        &acct,
        AccountAdmission::new(
            AdmissionBudget::default(),
            pool.clone(),
            thegn_core::calendar::Tz::UTC,
        ),
    );
    let (from, to) = window();
    let page = backend
        .list_events(from, to, &caldav::scope_token(&[], "UTC", "expired"))
        .await
        .unwrap();
    assert_eq!(page.events().len(), 3);
    assert_eq!(pool.in_use(), page.reserved());
    drop(page);
    assert_eq!(pool.in_use(), (0, 0));
    server.abort();
}

#[tokio::test]
async fn a_long_history_feed_only_counts_the_sync_window() {
    // A subscribed feed with years of history: previously accepted in full,
    // it must not now be refused just because the history is long.
    let mut feed = String::from("BEGIN:VCALENDAR\r\n");
    for i in 0..3_000 {
        writeln!(
            feed,
            "BEGIN:VEVENT\r\nUID:old{i}\r\nDTSTART:20190301T090000Z\r\nEND:VEVENT\r"
        )
        .expect("writing to String cannot fail");
    }
    feed.push_str(
        "BEGIN:VEVENT\r\nUID:now\r\nDTSTART:20260821T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
    );
    let (address, _hits, server) =
        serve_fixed(axum::http::StatusCode::OK, "text/calendar", feed).await;
    let acct = CalendarAccount {
        url: format!("http://{address}/feed.ics"),
        allow_private_network: true,
        ..account("u", CalendarProviderKind::IcsUrl)
    };
    let (from, to) = window();
    let page = ics_url::IcsUrlBackend::new(&acct, budget_of(10))
        .list_events(from, to, "")
        .await
        .unwrap();
    assert_eq!(page.events().len(), 1);
    assert_eq!(page.events()[0].uid, "now");
    server.abort();
}

#[test]
fn caldav_unescaping_is_single_pass_and_sized_before_it_runs() {
    let xml = "<multistatus xmlns=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\"><response><href>/a&amp;b.ics</href><propstat><prop><c:calendar-data>A &amp;amp; &lt;b&gt; &quot;c&quot; &apos;d&apos;</c:calendar-data></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>";
    let (r, _) = caldav::parse_multistatus(xml).unwrap();
    assert_eq!(r[0].href, "/a&b.ics");
    assert_eq!(r[0].ics, "A &amp; <b> \"c\" 'd'");
    let unknown = xml.replace("&apos;d&apos;", "&apos;d&apos; &bogus;");
    assert!(matches!(
        caldav::parse_multistatus(&unknown),
        Err(CalendarError::Parse(_))
    ));
    // An enormous escaped href is refused on its raw size.
    let huge = format!(
        "<multistatus xmlns=\"DAV:\"><response><href>&amp;{}</href><status>HTTP/1.1 404 Gone</status></response></multistatus>",
        "x".repeat(crate::http::MAX_REQUEST_BYTES)
    );
    assert!(matches!(
        caldav::parse_multistatus(&huge),
        Err(CalendarError::BodyLimit(_))
    ));
}

// --- home zone reaches every backend (THE-464) ------------------------------

const FLOATING_AND_EXPLICIT: &str = "\
BEGIN:VCALENDAR
BEGIN:VEVENT
UID:float
SUMMARY:Floating
DTSTART:20260821T093000
DTEND:20260821T103000
END:VEVENT
BEGIN:VEVENT
UID:utc
SUMMARY:Explicit UTC
DTSTART:20260821T093000Z
DTEND:20260821T103000Z
END:VEVENT
BEGIN:VEVENT
UID:tzid
SUMMARY:Explicit TZID
DTSTART;TZID=America/New_York:20260821T093000
DTEND;TZID=America/New_York:20260821T103000
END:VEVENT
END:VCALENDAR";

fn start_zone_of(page: &EventPage, uid: &str) -> Option<String> {
    let e = page.events().iter().find(|e| e.title == uid)?;
    match &e.start {
        thegn_core::calendar::EventTime::Zoned { zone, .. } => Some(zone.as_str().to_string()),
        // A trailing `Z` parses to an absolute instant, which no zone touches.
        thegn_core::calendar::EventTime::Instant { .. } => Some("UTC".to_string()),
        _ => None,
    }
}

#[test]
fn the_router_anchors_floating_times_to_the_configured_home_zone() {
    let t = Tmp::new("home-zone");
    std::fs::write(t.0.join("a.ics"), FLOATING_AND_EXPLICIT).unwrap();
    for zone in ["Asia/Kolkata", "America/Los_Angeles", "Pacific/Auckland"] {
        let cfg = CalendarConfig {
            home_zone: zone.into(),
            accounts: vec![CalendarAccount {
                path: t.0.join("a.ics").display().to_string(),
                ..account("a", CalendarProviderKind::Ics)
            }],
            ..CalendarConfig::default()
        };
        let (from, to) = window();
        let results = block_on(router(&cfg).list_events(from, to, &BTreeMap::new()));
        let page = results[0].result.as_ref().unwrap();
        assert_eq!(start_zone_of(page, "Floating").as_deref(), Some(zone));
        // Explicit zones are never rewritten by the home zone.
        assert_eq!(start_zone_of(page, "Explicit UTC").as_deref(), Some("UTC"));
        assert_eq!(
            start_zone_of(page, "Explicit TZID").as_deref(),
            Some("America/New_York")
        );
    }
}

#[tokio::test]
async fn changing_home_zone_discards_the_ics_cursor_and_reanchors_cached_floating_events() {
    use axum::{http::HeaderMap, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let validators = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
    let seen = validators.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(axum::routing::any(move |headers: HeaderMap| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(
                        headers
                            .get(axum::http::header::IF_NONE_MATCH)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                    );
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "text/calendar"), ("etag", "rev-1")],
                        FLOATING_AND_EXPLICIT,
                    )
                        .into_response()
                }
            })),
        )
        .await
        .unwrap();
    });

    let acct = CalendarAccount {
        url: format!("http://{address}/feed.ics"),
        allow_private_network: true,
        ..account("feed", CalendarProviderKind::IcsUrl)
    };
    let (from, to) = window();
    let make_cfg = |zone: &str| CalendarConfig {
        home_zone: zone.into(),
        accounts: vec![acct.clone()],
        ..CalendarConfig::default()
    };
    let first = router(&make_cfg("Asia/Kolkata"));
    let one = first.list_events(from, to, &BTreeMap::new()).await;
    let page = one[0].result.as_ref().unwrap();
    let token = page.sync_token().to_owned();
    assert_eq!(page.mode(), PageMode::Snapshot);
    assert_eq!(
        start_zone_of(page, "Floating").as_deref(),
        Some("Asia/Kolkata")
    );

    let second = router(&make_cfg("America/Los_Angeles"));
    let two = second
        .list_events(from, to, &BTreeMap::from([("feed".to_string(), token)]))
        .await;
    let page = two[0].result.as_ref().unwrap();
    assert_eq!(page.mode(), PageMode::Snapshot);
    assert_eq!(
        start_zone_of(page, "Floating").as_deref(),
        Some("America/Los_Angeles")
    );
    assert_eq!(*validators.lock().unwrap(), vec![None, None]);
    server.abort();
}

#[test]
fn every_backend_is_built_with_the_zone_it_was_given() {
    let kolkata = AccountAdmission::isolated(
        AdmissionBudget::default(),
        thegn_core::calendar::Tz::Asia__Kolkata,
    );
    assert_eq!(kolkata.zone(), thegn_core::calendar::Tz::Asia__Kolkata);
    // The plugin sees the same zone in its environment.
    let b = command::CommandBackend::new(&command_account("true"), kolkata);
    let (from, to) = window();
    let env = b.query_env(from, to, "");
    assert_eq!(env["THEGN_CAL_HOME_ZONE"], "Asia/Kolkata");
}

// --- page mode is independent of the returned cursor (THE-452) --------------

fn caldav_acct(address: std::net::SocketAddr) -> CalendarAccount {
    CalendarAccount {
        url: format!("http://{address}/cal/"),
        allow_private_network: true,
        ..account("dav", CalendarProviderKind::CalDav)
    }
}

#[tokio::test]
async fn a_full_caldav_snapshot_that_returns_a_token_is_still_a_snapshot() {
    let (address, _hits, server) = serve_fixed(
        axum::http::StatusCode::MULTI_STATUS,
        "application/xml",
        multistatus(2, 1),
    )
    .await;
    let (from, to) = window();
    let page = caldav::CalDavBackend::new(&caldav_acct(address), adm())
        .list_events(from, to, "")
        .await
        .unwrap();
    assert_eq!(page.mode(), PageMode::Snapshot);
    assert_eq!(
        page.sync_token(),
        caldav::scope_token(&[], "UTC", "tok-next")
    );
    assert!(
        page.deleted().is_empty(),
        "a snapshot carries no tombstones"
    );
    server.abort();
}

#[tokio::test]
async fn a_caldav_delta_without_a_next_token_falls_back_to_snapshot() {
    let delta = multistatus(1, 0).replace("<d:sync-token>tok-next</d:sync-token>", "");
    let snapshot = multistatus(1, 0);
    let (address, requests, server) = serve_caldav_delta_then_snapshot(delta, snapshot).await;
    let (from, to) = window();
    let page = caldav::CalDavBackend::new(&caldav_acct(address), adm())
        .list_events(from, to, &caldav::scope_token(&[], "UTC", "tok-prev"))
        .await
        .unwrap();
    assert_eq!(page.mode(), PageMode::Snapshot);
    assert_eq!(
        page.sync_token(),
        caldav::scope_token(&[], "UTC", "tok-next")
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
    server.abort();
}

#[test]
fn page_construction_rejects_contradictory_modes() {
    let ev = |mode, deleted: Vec<String>| EventPage::try_new(mode, vec![], deleted, "t", &adm());
    assert!(ev(PageMode::Delta, vec!["a".into()]).is_ok());
    assert!(ev(PageMode::Snapshot, vec!["a".into()]).is_err());
    assert!(ev(PageMode::Reset, vec!["a".into()]).is_err());
    assert!(ev(PageMode::Unchanged, vec![]).is_err());
    assert!(EventPage::unchanged("t", &adm()).unwrap().is_unchanged());
}

#[test]
fn unchanged_page_retains_admission_for_its_sync_token() {
    let admission = adm();
    let token = "cursor";
    let page = EventPage::unchanged(token, &admission).unwrap();

    assert_eq!(page.reserved(), (0, token.len()));
    assert_eq!(admission.pool().in_use(), page.reserved());
    drop(page);
    assert_eq!(admission.pool().in_use(), (0, 0));
}

#[test]
fn unchanged_page_rejects_a_sync_token_over_the_account_byte_budget() {
    let admission = adm();
    let token = "x".repeat(AdmissionBudget::default().account_bytes() + 1);

    assert!(matches!(
        EventPage::unchanged(token, &admission),
        Err(CalendarError::Admission(_))
    ));
}

#[test]
fn a_plugin_declares_its_page_mode() {
    // A snapshot may carry a cursor; the request had one, and the mode still wins.
    let run = |script: &str, token: &str| {
        let b = command::CommandBackend::new(&command_account(script), adm());
        let (from, to) = window();
        block_on(b.list_events(from, to, &ics_url::stored_cursor("UTC", token)))
    };
    let snap = run(
        r#"echo '{"method":"events","params":{"mode":"snapshot","sync_token":"c2"}}'"#,
        "c1",
    )
    .unwrap();
    assert_eq!(
        (snap.mode(), snap.sync_token()),
        (
            PageMode::Snapshot,
            ics_url::stored_cursor("UTC", "c2").as_str()
        )
    );
    let delta = run(
        r#"echo '{"method":"events","params":{"mode":"delta"}}'"#,
        "c1",
    )
    .unwrap();
    assert_eq!(delta.mode(), PageMode::Delta);
    assert!(delta.sync_token().is_empty());
    let reset = run(
        r#"echo '{"method":"events","params":{"mode":"reset"}}'"#,
        "c1",
    )
    .unwrap();
    assert_eq!(reset.mode(), PageMode::Reset);
    let same = run(
        r#"echo '{"method":"events","params":{"mode":"unchanged"}}'"#,
        "c1",
    )
    .unwrap();
    assert!(same.is_unchanged());
    assert_eq!(
        same.sync_token(),
        ics_url::stored_cursor("UTC", "c1"),
        "the request cursor is kept"
    );
    // Contradictions fail closed instead of guessing.
    assert!(
        run(
            r#"echo '{"method":"events","params":{"mode":"delta"}}'"#,
            ""
        )
        .is_err()
    );
    assert!(
        run(
            r#"echo '{"method":"events","params":{"mode":"unchanged"}}'"#,
            ""
        )
        .is_err()
    );
    assert!(
        run(
            r#"echo '{"method":"events","params":{"mode":"bogus"}}'"#,
            "c1"
        )
        .is_err()
    );
    assert!(
        run(
            r#"echo '{"method":"events","params":{"mode":"snapshot","deleted":["a"]}}'"#,
            "c1"
        )
        .is_err()
    );
    // A plugin that predates `mode` keeps the old reading.
    let legacy = run(
        r#"echo '{"method":"events","params":{"sync_token":"t"}}'"#,
        "",
    )
    .unwrap();
    assert_eq!(legacy.mode(), PageMode::Snapshot);
    let legacy = run(
        r#"echo '{"method":"events","params":{"sync_token":"t"}}'"#,
        "c1",
    )
    .unwrap();
    assert_eq!(legacy.mode(), PageMode::Delta);
}

async fn token_ref_server() -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use axum::response::IntoResponse;
    use axum::routing::any;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let accepts = Arc::new(AtomicUsize::new(0));
    let listener = CountingListener {
        inner: tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        accepts: Arc::clone(&accepts),
    };
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let auth_headers = Arc::new(Mutex::new(Vec::new()));
    let observed_hits = Arc::clone(&hits);
    let observed_auth = Arc::clone(&auth_headers);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().fallback(any(
                move |request: axum::http::Request<axum::body::Body>| {
                    let observed_hits = Arc::clone(&observed_hits);
                    let observed_auth = Arc::clone(&observed_auth);
                    async move {
                        observed_hits.fetch_add(1, Ordering::SeqCst);
                        let auth = request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        observed_auth.lock().unwrap().push(auth);
                        if request.method().as_str() == "REPORT" {
                            (
                                axum::http::StatusCode::MULTI_STATUS,
                                [("content-type", "application/xml")],
                                multistatus(0, 0),
                            )
                                .into_response()
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                [("content-type", "text/calendar")],
                                ics_feed(1),
                            )
                                .into_response()
                        }
                    }
                },
            )),
        )
        .await
        .unwrap();
    });
    (address, hits, auth_headers, accepts, server)
}

#[tokio::test]
async fn token_ref_unresolved_env_sends_no_request() {
    for provider in [CalendarProviderKind::IcsUrl, CalendarProviderKind::CalDav] {
        let (address, hits, _auth, accepts, server) = token_ref_server().await;
        let acct = CalendarAccount {
            url: format!("http://{address}/calendar"),
            token: "env:THEGN_TEST_UNSET_CALENDAR_TOKEN_486".into(),
            allow_private_network: true,
            ..account("token-ref-env", provider)
        };
        let (from, to) = window();
        let result = match provider {
            CalendarProviderKind::IcsUrl => {
                ics_url::IcsUrlBackend::new(&acct, adm())
                    .list_events(from, to, "")
                    .await
            }
            CalendarProviderKind::CalDav => {
                caldav::CalDavBackend::new(&acct, adm())
                    .list_events(from, to, "")
                    .await
            }
            _ => unreachable!(),
        };
        assert!(matches!(result, Err(CalendarError::Auth(_))));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 0);
        server.abort();
    }
}

#[tokio::test]
async fn token_ref_empty_file_and_keyring_fail_closed() {
    let empty_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(empty_file.path(), "\n").unwrap();
    let refs = [
        format!("file:{}", empty_file.path().display()),
        "keyring:the486-no-resolver".to_owned(),
    ];
    for token_ref in refs {
        for provider in [CalendarProviderKind::IcsUrl, CalendarProviderKind::CalDav] {
            let (address, hits, _auth, accepts, server) = token_ref_server().await;
            let acct = CalendarAccount {
                url: format!("http://{address}/calendar"),
                token: token_ref.clone(),
                allow_private_network: true,
                ..account("token-ref-file", provider)
            };
            let (from, to) = window();
            let result = match provider {
                CalendarProviderKind::IcsUrl => {
                    ics_url::IcsUrlBackend::new(&acct, adm())
                        .list_events(from, to, "")
                        .await
                }
                CalendarProviderKind::CalDav => {
                    caldav::CalDavBackend::new(&acct, adm())
                        .list_events(from, to, "")
                        .await
                }
                _ => unreachable!(),
            };
            assert!(matches!(result, Err(CalendarError::Auth(_))));
            assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 0);
            server.abort();
        }
    }
}

#[tokio::test]
async fn token_ref_error_text_is_redacted() {
    let (address, _hits, _auth, _accepts, server) = token_ref_server().await;
    let acct = CalendarAccount {
        url: format!("http://{address}/calendar"),
        token: "env:THEGN_TEST_UNSET_CALENDAR_TOKEN_486".into(),
        allow_private_network: true,
        ..account("token-ref-redacted", CalendarProviderKind::IcsUrl)
    };
    let (from, to) = window();
    let result = ics_url::IcsUrlBackend::new(&acct, adm())
        .list_events(from, to, "")
        .await;
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("unresolved calendar credential unexpectedly fetched"),
    };
    let display = error.to_string();
    let debug = format!("{error:?}");
    for text in [display, debug] {
        assert!(!text.contains("THEGN_TEST_UNSET_CALENDAR_TOKEN_486"));
        assert!(!text.contains("env:"));
    }
    server.abort();
}

#[tokio::test]
async fn token_ref_literal_and_file_tokens_still_authenticate() {
    // positive control: passes on main too
    // The historic literal token remains Basic auth for ICS URL accounts.
    let (address, _hits, auth, _accepts, server) = token_ref_server().await;
    let acct = CalendarAccount {
        url: format!("http://{address}/feed.ics"),
        username: "u".into(),
        token: "lit-secret".into(),
        allow_private_network: true,
        ..account("token-ref-literal", CalendarProviderKind::IcsUrl)
    };
    let (from, to) = window();
    ics_url::IcsUrlBackend::new(&acct, adm())
        .list_events(from, to, "")
        .await
        .unwrap();
    assert_eq!(
        auth.lock().unwrap().first().map(String::as_str),
        Some("Basic dTpsaXQtc2VjcmV0")
    );
    server.abort();

    // positive control: passes on main too; file tokens use bearer auth here.
    let token_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(token_file.path(), "file-secret\n").unwrap();
    let (address, _hits, auth, _accepts, server) = token_ref_server().await;
    let acct = CalendarAccount {
        url: format!("http://{address}/feed.ics"),
        token: format!("file:{}", token_file.path().display()),
        allow_private_network: true,
        ..account("token-ref-file", CalendarProviderKind::IcsUrl)
    };
    ics_url::IcsUrlBackend::new(&acct, adm())
        .list_events(from, to, "")
        .await
        .unwrap();
    assert_eq!(
        auth.lock().unwrap().first().map(String::as_str),
        Some("Bearer file-secret")
    );
    server.abort();

    // positive control: passes on main too; CalDAV preserves literal Basic auth.
    let (address, _hits, auth, _accepts, server) = token_ref_server().await;
    let acct = CalendarAccount {
        url: format!("http://{address}/dav/"),
        username: "u".into(),
        token: "lit-secret".into(),
        allow_private_network: true,
        ..account("token-ref-dav", CalendarProviderKind::CalDav)
    };
    caldav::CalDavBackend::new(&acct, adm())
        .list_events(from, to, "")
        .await
        .unwrap();
    assert_eq!(
        auth.lock().unwrap().first().map(String::as_str),
        Some("Basic dTpsaXQtc2VjcmV0")
    );
    server.abort();
}

#[tokio::test]
async fn token_ref_tokenless_account_sends_no_authorization() {
    // positive control: passes on main too
    let (address, hits, auth, _accepts, server) = token_ref_server().await;
    let acct = CalendarAccount {
        url: format!("http://{address}/feed.ics"),
        allow_private_network: true,
        ..account("token-ref-absent", CalendarProviderKind::IcsUrl)
    };
    let (from, to) = window();
    ics_url::IcsUrlBackend::new(&acct, adm())
        .list_events(from, to, "")
        .await
        .unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(auth.lock().unwrap().first().map(String::as_str), Some(""));
    server.abort();
}

#[test]
fn an_ics_file_with_a_startless_event_counts_a_quarantined_event() {
    let t = Tmp::new("ics-diagnostics-startless");
    let path = t.0.join("calendar.ics");
    let feed = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:e1\nSUMMARY:Standup\nDTSTART;TZID=UTC:20260821T093000\nDTEND;TZID=UTC:20260821T094500\nEND:VEVENT\nBEGIN:VEVENT\nUID:no-start\nSUMMARY:No start\nEND:VEVENT\nBEGIN:VEVENT\nUID:duplicate-start\nSUMMARY:Duplicate start\nDTSTART:20260821T090000Z\nDTSTART:20260821T100000Z\nEND:VEVENT\nEND:VCALENDAR";
    std::fs::write(&path, feed).unwrap();
    let (from, to) = window();

    let page =
        block_on(ics_backend(&path.display().to_string()).list_events(from, to, "")).unwrap();

    assert_eq!(page.events().len(), 1);
    assert!(
        page.diagnostics().quarantined_events >= 1,
        "diagnostics: {:?}",
        page.diagnostics()
    );
}

#[test]
fn an_ics_file_with_an_unknown_tzid_counts_an_unresolved_zone() {
    let t = Tmp::new("ics-diagnostics-tzid");
    let path = t.0.join("calendar.ics");
    let feed = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:unknown-zone\nSUMMARY:Unknown zone\nDTSTART;TZID=Nowhere/Invented:20260821T090000\nDTEND;TZID=Nowhere/Invented:20260821T100000\nEND:VEVENT\nEND:VCALENDAR";
    std::fs::write(&path, feed).unwrap();
    let (from, to) = window();

    let page =
        block_on(ics_backend(&path.display().to_string()).list_events(from, to, "")).unwrap();

    assert!(
        page.diagnostics().unresolved_zones >= 1,
        "diagnostics: {:?}",
        page.diagnostics()
    );
}

#[test]
fn a_vdir_sums_diagnostics_across_files() {
    let t = Tmp::new("vdir-diagnostics");
    for uid in ["one", "two"] {
        let path = t.0.join(format!("{uid}.ics"));
        let feed = format!(
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:bad-{uid}\nEND:VEVENT\nBEGIN:VEVENT\nUID:duplicate-{uid}\nDTSTART:20260821T090000Z\nDTSTART:20260821T100000Z\nEND:VEVENT\nEND:VCALENDAR"
        );
        std::fs::write(path, feed).unwrap();
    }
    let (from, to) = window();

    let page = block_on(ics_backend(&t.0.display().to_string()).list_events(from, to, "")).unwrap();

    assert!(
        page.diagnostics().quarantined_events >= 2,
        "diagnostics: {:?}",
        page.diagnostics()
    );
}

#[test]
fn a_clean_ics_file_has_no_diagnostics() {
    let t = Tmp::new("ics-diagnostics-clean");
    let path = t.0.join("calendar.ics");
    std::fs::write(&path, ONE_EVENT).unwrap();
    let (from, to) = window();

    let page =
        block_on(ics_backend(&path.display().to_string()).list_events(from, to, "")).unwrap();

    assert!(
        page.diagnostics().is_empty(),
        "diagnostics: {:?}",
        page.diagnostics()
    );
}

#[test]
fn page_diagnostics_break_down_rejections_without_double_counting() {
    let input = "BEGIN:VCALENDAR\n\
BEGIN:VEVENT\n\
UID:mixed\n\
DTSTART;VALUE=DATE:20261012\n\
DTEND:20261012T100000Z\n\
END:VEVENT\n\
BEGIN:VEVENT\n\
UID:valid\n\
DTSTART:20261012T110000Z\n\
DTEND:20261012T120000Z\n\
END:VEVENT\n\
END:VCALENDAR";
    let mut meter = thegn_core::calendar::AdmissionMeter::isolated(
        thegn_core::calendar::AdmissionBudget::default(),
    );
    let mut events = Vec::new();
    let mut report = thegn_core::calendar::ics::IcsReport::default();
    thegn_core::calendar::ics::parse_ics_window_reported(
        input,
        "UTC",
        None,
        &mut meter,
        &mut events,
        || Ok(()),
        &mut report,
    )
    .unwrap();

    assert_eq!(events.len(), 1);
    let diagnostics = PageDiagnostics::from_report(&report);
    assert_eq!(diagnostics.rejected.mixed_shape, 1);
    assert!(diagnostics.quarantined_events >= 1);
    assert_eq!(
        diagnostics.total(),
        diagnostics.quarantined_events
            + diagnostics.unresolved_zones
            + diagnostics.other
            + diagnostics.overflow
    );

    let mut combined = diagnostics;
    combined.absorb(diagnostics);
    assert_eq!(combined.rejected.mixed_shape, 2);
}

#[test]
fn diagnostics_budget_caps_retained_detail_across_three_pages() {
    let page = |q: usize, o: usize| PageDiagnostics {
        quarantined_events: q,
        other: o,
        rejected: RejectedEvents {
            mixed_shape: q,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut budget = DiagnosticsBudget::new(5);
    let mut total = PageDiagnostics::default();
    for _ in 0..3 {
        total.absorb_within(page(2, 1), &mut budget);
    }
    // 9 records offered, 5 retained, 4 truncated.
    assert_eq!(total.quarantined_events + total.other, 5);
    assert_eq!(total.truncated, 4);
    assert_eq!(budget.remaining(), 0);
    assert!(total.rejected.mixed_shape <= total.quarantined_events);
    let before = total;
    total.absorb_within(page(1, 0), &mut budget);
    assert_eq!(total.quarantined_events, before.quarantined_events);
    assert_eq!(total.truncated, 5);
    assert_eq!(total.total(), 10);
}

#[test]
fn diagnostics_budget_leaves_empty_page_default_and_absorb_saturates() {
    let mut budget = DiagnosticsBudget::default();
    let mut d = PageDiagnostics::default();
    d.absorb_within(PageDiagnostics::default(), &mut budget);
    assert_eq!(d, PageDiagnostics::default());
    assert_eq!(budget.remaining(), DEFAULT_DIAGNOSTICS_BUDGET);
    let mut max = PageDiagnostics {
        truncated: usize::MAX,
        other: usize::MAX,
        ..Default::default()
    };
    max.absorb(max);
    assert_eq!(max.truncated, usize::MAX);
    assert_eq!(max.other, usize::MAX);
}
