//! The `weather` view topic's producer: cache first, fetch when stale.
//!
//! This is the service half of what used to be `hydrate_weather.rs` in the UI
//! process. The decisions are the old ones, kept on purpose:
//!
//! 1. **Cache first, always.** A build answers from the `ui_state` cache row
//!    and never waits on the network, so a cold subscribe paints from disk and
//!    a restart inside the refresh interval makes no request.
//! 2. **A stale cache starts one background fetch** (single flight per cache
//!    key) that writes the cache and pokes the topic; the rebuild then
//!    publishes the fresh reading. The build itself returns at once.
//! 3. **A failure never touches the cache and never reaches a client.**
//!    Last-good survives; the only trace is a `tracing::warn!`. No status
//!    message and no toast.
//! 4. **Offline suppresses the round trip and nothing else** ([`should_fetch`]).
//!
//! The refresh cadence is the topic's [`next_refresh`]: one timer that exists
//! only while the topic is subscribed ([`super::views::TopicBuilder`]).
//!
//! **Whose config.** `[weather]` is read from the *service's* current
//! configuration ([`super::view_config::current`]): the snapshot it started
//! with until a reload is applied, the reloaded file after. A location,
//! provider or units change re-points the topic (the service's config watcher
//! pokes it); see `control-api.md`, "Seat versus workspace".

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use thegn_core::config_weather::WeatherConfig;
use thegn_core::connectivity::Connectivity;
use thegn_core::seam::SeamError;
use thegn_core::store::WorkspaceStore;
use thegn_core::view::{TopicId, WeatherReading, WeatherView};
use thegn_core::weather::WeatherSnapshot;

use super::service::DaemonService;
use super::views::Built;

/// The `ui_state` scope every cached reading lives under. The key beside it is
/// [`thegn_core::weather::cache_key`] — one row per (provider, location, units).
pub(crate) const CACHE_SCOPE: &str = "weather";

/// Cache keys with a fetch in flight (rule 2's single flight).
static FETCHING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Releases a key from [`FETCHING`] however the fetch ends.
struct Flight(String);

impl Flight {
    fn take(key: &str) -> Option<Self> {
        let mut set = FETCHING.lock().unwrap_or_else(|p| p.into_inner());
        set.insert(key.to_owned()).then(|| Self(key.to_owned()))
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        FETCHING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

/// Ignore small wall-clock adjustments while rejecting timestamps left ahead
/// by a corrected system clock.
const MAX_FUTURE_FETCH_SKEW_SECS: i64 = 300;

/// How long until the topic should be rebuilt on its own: the floored refresh
/// interval, or `None` while weather is inert (no timer at all).
pub(crate) fn next_refresh(cfg: &WeatherConfig) -> Option<Duration> {
    cfg.poll_secs().map(Duration::from_secs)
}

/// Whether the network round trip is worth making, given what the cache holds.
///
/// Pure. `cached_at` is the cached reading's `fetched_at` (`None` when nothing
/// is cached); `now` is unix seconds. A `false` never means "no data": the
/// cached reading is what the build publishes.
pub(crate) fn should_fetch(
    cfg: &WeatherConfig,
    cached_at: Option<i64>,
    now: i64,
    offline: bool,
) -> bool {
    if !cfg.is_active() {
        return false;
    }
    // A reading stamped well in the future (written before a clock correction)
    // is never "fresh": fetch, unless offline.
    if cached_at.is_some_and(|at| at.saturating_sub(now) > MAX_FUTURE_FETCH_SKEW_SECS) {
        return !offline;
    }
    // A restart inside the interval costs zero requests. `refresh_secs` is
    // already floored, so a stray `0` cannot turn this into "always fetch".
    if let Some(at) = cached_at
        && thegn_core::time_policy::is_fresh(now, Some(at), cfg.refresh_secs())
    {
        return false;
    }
    // Offline: nothing to gain from the attempt, and its failure would decay
    // the recovery backoff for no reason.
    !offline
}

/// Read the cached reading for `key`. A row that fails to deserialize is from
/// another shape; it is ignored and the fetch replaces it.
fn read_cache(db: &thegn_core::db::Db, key: &str) -> Option<WeatherSnapshot> {
    let json = match db.get_ui_state(CACHE_SCOPE, key) {
        Ok(value) => value?,
        Err(error) => {
            tracing::debug!(target: "thegn::weather", %error, "weather cache read failed");
            return None;
        }
    };
    serde_json::from_str(&json).ok()
}

/// Read the canonical cache row, then the pre-normalization row if it exists.
/// The legacy order keeps whitespace that a dropped control character shielded
/// from `trim`, preserving snapshots written before the cache key fix.
fn read_cache_for_config(
    db: &thegn_core::db::Db,
    cfg: &WeatherConfig,
    key: &str,
    units: thegn_core::weather::Units,
) -> Option<WeatherSnapshot> {
    read_cache(db, key).or_else(|| {
        let location: String = cfg
            .location
            .trim()
            .to_lowercase()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let legacy_key = format!(
            "{}|{}|{}",
            cfg.provider.as_str(),
            location,
            units.as_str()
        );
        (legacy_key != key)
            .then(|| read_cache(db, &legacy_key))
            .flatten()
    })
}

/// Persist a fresh reading. Best-effort: the provider is the source of truth
/// and the cache only saves the next start one request.
fn write_cache(svc: &DaemonService, key: &str, snapshot: &WeatherSnapshot) {
    let json = match serde_json::to_string(snapshot) {
        Ok(json) => json,
        Err(error) => {
            tracing::debug!(target: "thegn::weather", %error, "weather snapshot did not serialize");
            return;
        }
    };
    let db = svc.db.lock().unwrap_or_else(|p| p.into_inner());
    if let Err(error) = db.set_ui_state(CACHE_SCOPE, key, &json) {
        tracing::debug!(target: "thegn::weather", %error, "weather cache write failed");
    }
}

fn body(reading: Option<WeatherReading>) -> Built {
    crate::daemon::views::fitted(WeatherView {
        reading,
        truncated: false,
    })
}

/// Build the `weather` topic: the cached reading now, plus a background fetch
/// when it is stale.
pub(crate) async fn build(svc: &Arc<DaemonService>) -> Built {
    let cfg = super::view_config::current(svc).weather.clone();
    if !cfg.is_active() {
        return body(None);
    }
    let units = cfg.resolved_units(crate::calendar_docs::CalendarDocs::env_locale().as_deref());
    let key = thegn_core::weather::cache_key(cfg.provider.as_str(), &cfg.location, units);
    let svc_for_cache = svc.clone();
    let cache_key = key.clone();
    let cache_cfg = cfg.clone();
    let cached = tokio::task::spawn_blocking(move || {
        let db = svc_for_cache.db.lock().unwrap_or_else(|p| p.into_inner());
        read_cache_for_config(&db, &cache_cfg, &cache_key, units)
    })
        .await
        .unwrap_or_else(|error| {
            tracing::debug!(target: "thegn::weather", %error, "weather cache task failed");
            None
        });
    let offline = thegn_core::connectivity::current() == Connectivity::Offline;
    if should_fetch(
        &cfg,
        cached.as_ref().map(|snapshot| snapshot.fetched_at),
        thegn_core::util::now(),
        offline,
    ) && let Some(flight) = Flight::take(&key)
    {
        let svc = svc.clone();
        tokio::spawn(async move { fetch(svc, cfg, units, key, flight).await });
    }
    body(cached.as_ref().map(thegn_core::weather::to_reading))
}

/// One provider round trip. Writes the cache and pokes the topic on success.
async fn fetch(
    svc: Arc<DaemonService>,
    cfg: WeatherConfig,
    units: thegn_core::weather::Units,
    key: String,
    _flight: Flight,
) {
    let Some(provider) = thegn_svc::weather::provider_for(&cfg, units) else {
        return;
    };
    let provider_id = provider.provider_id();
    match provider.fetch().await {
        Ok(snapshot) => {
            thegn_core::connectivity::report_success();
            let writer = svc.clone();
            let write = tokio::task::spawn_blocking(move || write_cache(&writer, &key, &snapshot));
            if let Err(error) = write.await {
                tracing::debug!(target: "thegn::weather", %error, "weather cache write task failed");
            }
            svc.views.poke(&TopicId::Weather);
        }
        Err(error) => {
            // Only a transport failure is evidence about the link: an `Api` or
            // a `Parse` means the service answered.
            if error.is_transient() {
                thegn_core::connectivity::report_failure();
            }
            // The provider id and the error never carry the configured
            // location, the one piece of user data this feature holds.
            tracing::warn!(
                target: "thegn::weather",
                provider = provider_id,
                %error,
                "weather fetch failed — keeping the cached reading"
            );
        }
    }
}

#[cfg(test)]
#[path = "view_weather_tests.rs"]
mod tests;
