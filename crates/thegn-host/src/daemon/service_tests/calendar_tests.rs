use super::*;

/// `calendar.events` reads the cache through the service and rejects a
/// malformed window as a bad request; `calendar.clocks` leads with home.
#[tokio::test]
async fn calendar_reads_serve_the_cache_and_config() {
    use thegn_core::calendar::{CalEvent, EventTime};
    use thegn_core::store::{CalendarRow, CalendarStore};
    let mut config = thegn_core::config::Config::default();
    config.calendar.home_zone = "UTC".into();
    config.calendar.accounts = vec![thegn_core::config_calendar::CalendarAccount {
        name: "work".into(),
        provider: thegn_core::config_calendar::CalendarProviderKind::Ics,
        enabled: true,
        ..thegn_core::config_calendar::CalendarAccount::default()
    }];
    let (svc, _rx) = service_with_config(0, config);
    let at: chrono::DateTime<chrono::Utc> = "2026-03-10T09:00:00Z".parse().unwrap();
    let ev = CalEvent::new(
        "u1",
        "standup",
        EventTime::Instant { at },
        EventTime::Instant {
            at: at + chrono::Duration::hours(1),
        },
    );
    {
        let db = svc.db.lock().unwrap();
        db.put_calendar_events(
            "work",
            &[CalendarRow {
                uid: "u1".into(),
                calendar: String::new(),
                start_ms: at.timestamp_millis(),
                end_ms: at.timestamp_millis() + 3_600_000,
                recurring: false,
                json: serde_json::to_string(&ev).unwrap(),
                ..Default::default()
            }],
        )
        .unwrap();
    }
    let got = svc
        .calendar_events("2026-03-01", "2026-03-31")
        .await
        .unwrap();
    assert_eq!(got.events.len(), 1);
    assert_eq!(got.events[0].title, "standup");
    assert_eq!(got.skipped_rows, 0);
    assert!(!got.incomplete);
    assert!(matches!(
        svc.calendar_events("garbage", "2026-03-31").await,
        Err(ControlError::InvalidArgument(_))
    ));
    let clocks = svc.calendar_clocks().await.unwrap();
    assert_eq!(clocks[0]["is_home"], true);
}

#[tokio::test]
async fn calendar_events_requires_active_accounts_and_filters_removed_accounts() {
    use thegn_core::calendar::{CalEvent, EventTime};
    use thegn_core::config_calendar::{CalendarAccount, CalendarProviderKind};
    use thegn_core::store::{CalendarRow, CalendarStore};
    let at: chrono::DateTime<chrono::Utc> = "2026-03-10T09:00:00Z".parse().unwrap();
    let event = |uid: &str| {
        CalEvent::new(
            uid,
            uid,
            EventTime::Instant { at },
            EventTime::Instant {
                at: at + chrono::Duration::hours(1),
            },
        )
    };
    let mut config = thegn_core::config::Config::default();
    config.calendar.home_zone = "UTC".into();
    config.calendar.accounts = vec![CalendarAccount {
        name: "current".into(),
        provider: CalendarProviderKind::Ics,
        enabled: true,
        ..CalendarAccount::default()
    }];
    let (svc, _rx) = service_with_config(0, config);
    {
        let db = svc.db.lock().unwrap();
        let row_for = |uid: &str| CalendarRow {
            uid: uid.into(),
            calendar: String::new(),
            start_ms: at.timestamp_millis(),
            end_ms: at.timestamp_millis() + 3_600_000,
            recurring: false,
            json: serde_json::to_string(&event(uid)).unwrap(),
            ..Default::default()
        };
        db.put_calendar_events("current", &[row_for("active")])
            .unwrap();
        db.put_calendar_events("removed", &[row_for("removed")])
            .unwrap();
    }
    let got = svc
        .calendar_events("2026-03-01", "2026-03-31")
        .await
        .unwrap();
    assert_eq!(
        got.events
            .iter()
            .map(|e| e.uid.as_str())
            .collect::<Vec<_>>(),
        ["active"]
    );

    let (svc, _rx) = service_with_config(0, thegn_core::config::Config::default());
    assert!(matches!(
        svc.calendar_events("2026-03-01", "2026-03-31").await,
        Err(ControlError::Unimplemented("calendar is not configured"))
    ));

    let mut disabled = thegn_core::config::Config::default();
    disabled.calendar.enabled = false;
    let (svc, _rx) = service_with_config(0, disabled);
    assert!(matches!(
        svc.calendar_events("2026-03-01", "2026-03-31").await,
        Err(ControlError::Unimplemented("calendar is not configured"))
    ));
}
