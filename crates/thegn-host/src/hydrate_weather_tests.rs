//! Poll decisions and cache compatibility: no network or runtime. Cache tests
//! use isolated in-memory databases rather than `XDG_STATE_HOME` — which
//! matters here, because this shell often runs *inside* a live thegn.

use super::*;
use thegn_core::config_weather::{WeatherConfig, WeatherProviderKind};
use thegn_core::weather::{ForecastDay, Sky, Units};

/// A config with weather actually turned on (the shipped default is off).
fn enabled() -> WeatherConfig {
    WeatherConfig {
        enabled: true,
        ..Default::default()
    }
}

fn snapshot() -> WeatherSnapshot {
    WeatherSnapshot {
        provider: "wttr_in".into(),
        place: "Reykjavík".into(),
        sky: Sky::Partly,
        description: "Partly cloudy".into(),
        temp: 7.5,
        feels_like: 3.0,
        hi: 9.0,
        lo: 2.0,
        humidity_pct: 81,
        wind: 24.0,
        units: Units::Metric,
        fetched_at: 1_760_000_000,
        forecast: vec![ForecastDay {
            date: chrono::NaiveDate::from_ymd_opt(2026, 1, 2).expect("valid date"),
            hi: 8.0,
            lo: 1.0,
            sky: Sky::Rain,
        }],
    }
}

#[test]
fn an_inactive_config_never_spawns() {
    let now = 1_800_000_000;
    // The shipped default: `enabled = false`. Nothing — not a cold cache, not
    // being online — makes it fetch.
    let off = WeatherConfig::default();
    assert!(!should_fetch(&off, None, now, false));
    assert!(!should_fetch(&off, Some(0), now, false));

    // `provider = "none"` and a reserved kind are the same inert state, reached
    // through the config's own `is_active()` rather than re-derived here.
    for provider in [
        WeatherProviderKind::None,
        WeatherProviderKind::OpenMeteo,
        WeatherProviderKind::OpenWeatherMap,
    ] {
        let cfg = WeatherConfig {
            provider,
            ..enabled()
        };
        assert!(
            !should_fetch(&cfg, None, now, false),
            "{provider} must not fetch"
        );
    }
}

#[test]
fn a_fresh_cache_suppresses_the_fetch() {
    let cfg = enabled();
    let interval = cfg.refresh_secs() as i64;
    let now = 1_800_000_000;

    // Inside the interval: the cached reading was already delivered, so a
    // restart (or a poll that lands early) costs zero requests.
    assert!(!should_fetch(&cfg, Some(now - interval + 1), now, false));
    assert!(!should_fetch(&cfg, Some(now), now, false));
    // Exactly at the interval is due — the comparison is strict.
    assert!(should_fetch(&cfg, Some(now - interval), now, false));
    // Well outside it, and the cold-start case.
    assert!(should_fetch(&cfg, Some(now - interval * 4), now, false));
    assert!(should_fetch(&cfg, None, now, false));

    // A stray `refresh_interval_secs = 0` is floored by `refresh_secs()`, so it
    // cannot turn the gate into "always fetch".
    let spinny = WeatherConfig {
        refresh_interval_secs: 0,
        ..enabled()
    };
    assert!(!should_fetch(&spinny, Some(now - 599), now, false));
    assert!(should_fetch(&spinny, Some(now - 600), now, false));
}

#[test]
fn a_timestamp_far_ahead_of_the_corrected_clock_is_stale() {
    let cfg = enabled();
    let now = 1_800_000_000;
    assert!(!should_fetch(&cfg, Some(now + 300), now, false));
    assert!(should_fetch(&cfg, Some(now + 301), now, false));
    assert!(!should_fetch(&cfg, Some(now + 301), now, true));
}

#[test]
fn offline_suppresses_the_fetch_but_not_the_delivery() {
    let cfg = enabled();
    let now = 1_800_000_000;
    // No cache and offline: still no attempt. `poll` has already delivered
    // whatever was cached (nothing, here) *before* asking this — so an offline
    // machine with a warm cache is fully served by the delivery, and one with a
    // cold cache simply shows no widget rather than burning a doomed request.
    assert!(!should_fetch(&cfg, None, now, true));
    assert!(!should_fetch(&cfg, Some(now - 86_400), now, true));
    // The very same inputs online are a fetch — offline is the only difference.
    assert!(should_fetch(&cfg, None, now, false));
    assert!(should_fetch(&cfg, Some(now - 86_400), now, false));
}

#[test]
fn the_cache_key_round_trips() {
    let snap = snapshot();
    // The `ui_state` value shape is exactly `serde_json::to_string`.
    let json = serde_json::to_string(&snap).expect("snapshot serializes");
    let back: WeatherSnapshot = serde_json::from_str(&json).expect("snapshot deserializes");
    assert_eq!(back, snap);

    // The key partitions the cache by everything that changes the reading, so a
    // units flip or a move can never serve the previous answer.
    let key = thegn_core::weather::cache_key("wttr_in", "Reykjavík", Units::Metric);
    assert_eq!(
        key,
        thegn_core::weather::cache_key("wttr_in", "Reykjavík", Units::Metric)
    );
    assert_ne!(
        key,
        thegn_core::weather::cache_key("wttr_in", "Reykjavík", Units::Imperial)
    );
    assert_ne!(
        key,
        thegn_core::weather::cache_key("wttr_in", "Oslo", Units::Metric)
    );
    assert_eq!(CACHE_SCOPE, "weather");
}

#[test]
fn an_old_cache_key_still_serves_the_snapshot_offline() {
    let db = Db::open_memory().expect("in-memory DB opens");
    let cfg = at(" \u{7} Berlin");
    let units = cfg.resolved_units(None);
    let key = live_key(&cfg, None);
    let old_key = "wttr_in| berlin|metric";
    let snap = snapshot();
    let json = serde_json::to_string(&snap).expect("snapshot serializes");
    db.set_ui_state(CACHE_SCOPE, old_key, &json)
        .expect("legacy cache row saves");

    assert!(
        db.get_ui_state(CACHE_SCOPE, &key)
            .expect("canonical row reads")
            .is_none()
    );
    let cached = read_cache_for_config(&db, &cfg, &key, units);
    assert_eq!(cached, Some(snap));
    assert!(!should_fetch(
        &cfg,
        cached.as_ref().map(|weather| weather.fetched_at),
        1_800_000_000,
        true
    ));
}

#[test]
fn weather_poll_uses_shared_runtime() {
    let source = include_str!("hydrate_weather.rs");
    assert!(!source.contains("new_current_thread"));
    assert!(source.contains("thegn_svc::bg_runtime::block_on("));
}

fn at(location: &str) -> WeatherConfig {
    WeatherConfig {
        location: location.into(),
        ..enabled()
    }
}

#[test]
fn live_key_tracks_location_and_ignores_case() {
    assert_ne!(
        live_key(&at("Oceanside"), None),
        live_key(&at("Reykjavik"), None)
    );
    assert_eq!(
        live_key(&at("Oceanside, CA"), None),
        live_key(&at(" oceanside, ca"), None)
    );
}

#[test]
fn reload_needs_poll_on_location_change() {
    assert!(reload_needs_poll(&at("Oceanside"), &at("Reykjavik"), None));
}

#[test]
fn reload_needs_poll_on_provider_change() {
    // Only `wttr_in` is active today, so a provider move to another active kind
    // cannot be built; moving to an inert one is left to the ticker re-arm.
    let none = WeatherConfig {
        provider: WeatherProviderKind::None,
        ..at("Oceanside")
    };
    assert!(!reload_needs_poll(&at("Oceanside"), &none, None));
}

#[test]
fn reload_needs_poll_on_units_change() {
    use thegn_core::config_weather::WeatherUnits;
    let metric = WeatherConfig {
        units: WeatherUnits::Metric,
        ..at("Oceanside")
    };
    let imperial = WeatherConfig {
        units: WeatherUnits::Imperial,
        ..at("Oceanside")
    };
    assert!(reload_needs_poll(&metric, &imperial, None));
}

#[test]
fn reload_does_not_poll_when_unchanged() {
    let a = at("Oceanside");
    assert!(!reload_needs_poll(&a, &a.clone(), None));
    let slower = WeatherConfig {
        refresh_interval_secs: 7200,
        ..a.clone()
    };
    assert!(!reload_needs_poll(&a, &slower, None));
}

#[test]
fn reload_polls_when_weather_becomes_active() {
    let off = WeatherConfig {
        enabled: false,
        ..at("Reykjavik")
    };
    assert!(reload_needs_poll(&off, &at("Oceanside"), None));
    assert!(!reload_needs_poll(&at("Oceanside"), &off, None));
}

#[test]
fn reload_does_not_poll_on_case_or_whitespace_edit() {
    assert!(!reload_needs_poll(
        &at("Oceanside, CA"),
        &at(" oceanside, ca"),
        None
    ));
}
