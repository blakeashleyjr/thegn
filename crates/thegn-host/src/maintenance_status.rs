//! Process-wide last/next run of each self-throttled maintenance pass, for the `status` view.
//!
//! A pass that has never started in this process is absent from the snapshot.
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use thegn_proto::view::MaintenancePassView;

#[derive(Clone, Copy)]
struct Stamp {
    last_run_ms: i64,
    interval_ms: i64,
    in_flight: bool,
}

fn registry() -> &'static Mutex<BTreeMap<&'static str, Stamp>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<&'static str, Stamp>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Stamp the start of a pass named `name` that may run again after `interval`.
pub(crate) fn record_start(name: &'static str, interval: Duration) {
    record_start_at(name, interval, now_ms());
}

fn record_start_at(name: &'static str, interval: Duration, now_ms: i64) {
    let mut map = registry().lock().unwrap_or_else(PoisonError::into_inner);
    map.insert(
        name,
        Stamp {
            last_run_ms: now_ms,
            interval_ms: i64::try_from(interval.as_millis()).unwrap_or(i64::MAX),
            in_flight: true,
        },
    );
}

/// Mark the pass named `name` as no longer running.
pub(crate) fn record_end(name: &'static str) {
    let mut map = registry().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(stamp) = map.get_mut(name) {
        stamp.in_flight = false;
    }
}

/// Every pass that has started in this process, sorted by name.
pub(crate) fn snapshot() -> Vec<MaintenancePassView> {
    let map = registry().lock().unwrap_or_else(PoisonError::into_inner);
    map.iter()
        .map(|(name, stamp)| MaintenancePassView {
            name: (*name).to_owned(),
            last_run_ms: stamp.last_run_ms,
            next_run_ms: stamp.last_run_ms.saturating_add(stamp.interval_ms),
            in_flight: stamp.in_flight,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_reports_last_next_and_in_flight() {
        const NAME: &str = "maintenance_status_test_pass";
        record_start_at(NAME, Duration::from_secs(300), 1_000);
        let row = snapshot()
            .into_iter()
            .find(|row| row.name == NAME)
            .expect("recorded pass is listed");
        assert_eq!(row.last_run_ms, 1_000);
        assert_eq!(row.next_run_ms, 301_000);
        assert!(row.in_flight);

        record_end(NAME);
        let row = snapshot()
            .into_iter()
            .find(|row| row.name == NAME)
            .expect("ended pass stays listed");
        assert!(!row.in_flight);
    }
}
