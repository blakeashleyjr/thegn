use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::thread::JoinHandle;

pub(crate) const MAX_ROWS: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PluginCounters {
    pub plugin: String,
    pub bridge: thegn_svc::plugin::BridgeStats,
    pub in_flight: usize,
    pub rejected: u64,
    pub timed_out: u64,
    pub lost: u64,
    pub queue_drops: u64,
    pub coalesced: u64,
    /// Scheduler ticks skipped because the previous one-shot run was busy.
    pub sched_skipped: u64,
    /// Scheduler ticks deferred because the global one-shot cap was full.
    pub sched_overloaded: u64,
}

impl From<&PluginCounters> for thegn_core::plugin_status::PluginStatusRow {
    fn from(row: &PluginCounters) -> Self {
        Self {
            plugin: row.plugin.clone(),
            in_flight: row.in_flight as u64,
            rejected: row.rejected,
            timed_out: row.timed_out,
            lost: row.lost,
            queue_drops: row.queue_drops,
            coalesced: row.coalesced,
            bridge: thegn_core::plugin_status::BridgeCounts {
                calls: row.bridge.calls,
                timed_out: row.bridge.timed_out,
                cancelled: row.bridge.cancelled,
                late_replies: row.bridge.late_replies,
                malformed: row.bridge.malformed,
                closed_wakeups: row.bridge.closed_wakeups,
            },
            sched_skipped: row.sched_skipped,
            sched_overloaded: row.sched_overloaded,
        }
    }
}

/// Per-plugin cumulative scheduler counts: `(skipped, overloaded)`.
type SchedMap = BTreeMap<String, (u64, u64)>;

/// Scheduler tick refusals, written by the scheduler thread on a refused tick
/// only and read at the UI's existing counter flush (no wake of its own).
static SCHED: LazyLock<Mutex<SchedMap>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Record a schedule entry's cumulative refused-tick totals. A plugin not yet
/// tracked is ignored once [`MAX_ROWS`] plugins are; the map never grows past
/// the published row cap.
pub(crate) fn record_sched(plugin: &str, skipped: u64, overloaded: u64) {
    let mut sched = SCHED.lock().unwrap_or_else(|error| error.into_inner());
    record_sched_into(&mut sched, plugin, skipped, overloaded);
}

fn record_sched_into(sched: &mut SchedMap, plugin: &str, skipped: u64, overloaded: u64) {
    if let Some(entry) = sched.get_mut(plugin) {
        *entry = (skipped, overloaded);
    } else if sched.len() < MAX_ROWS {
        sched.insert(plugin.to_owned(), (skipped, overloaded));
    }
}

/// Drop scheduler counts for plugins no longer loaded.
pub(crate) fn retain_sched(keep: impl Fn(&str) -> bool) {
    SCHED
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|plugin, _| keep(plugin));
}

/// Overlay the scheduler's refused-tick counts onto the published rows. A
/// plugin with nonzero counts gets a row; rows stay sorted by id and capped
/// at [`MAX_ROWS`].
pub(crate) fn merge_sched(rows: Vec<PluginCounters>) -> Vec<PluginCounters> {
    let sched = SCHED.lock().unwrap_or_else(|error| error.into_inner());
    merge_sched_from(rows, &sched)
}

fn merge_sched_from(rows: Vec<PluginCounters>, sched: &SchedMap) -> Vec<PluginCounters> {
    let mut rows: BTreeMap<String, PluginCounters> = rows
        .into_iter()
        .map(|row| (row.plugin.clone(), row))
        .collect();
    for (plugin, &(skipped, overloaded)) in sched {
        if skipped > 0 || overloaded > 0 {
            let row = rows
                .entry(plugin.clone())
                .or_insert_with(|| PluginCounters {
                    plugin: plugin.clone(),
                    ..Default::default()
                });
            row.sched_skipped = skipped;
            row.sched_overloaded = overloaded;
        }
    }
    rows.into_values().take(MAX_ROWS).collect()
}

#[cfg(test)]
pub(crate) fn sched_counts(plugin: &str) -> Option<(u64, u64)> {
    SCHED
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(plugin)
        .copied()
}

/// Overlay each live bridge's counters onto the published rows (one bridge
/// per provider plugin, keyed by plugin id). A plugin that already has a row
/// always carries its bridge counters (including `calls`); a plugin whose
/// displayed bridge counters are all zero adds no new row. Rows stay sorted by
/// id and capped at [`MAX_ROWS`].
pub(crate) fn merge_bridge(
    rows: Vec<PluginCounters>,
    bridge: &BTreeMap<String, thegn_svc::plugin::BridgeStats>,
) -> Vec<PluginCounters> {
    let mut rows: BTreeMap<String, PluginCounters> = rows
        .into_iter()
        .map(|row| (row.plugin.clone(), row))
        .collect();
    for (plugin, stats) in bridge {
        let has_displayed_counts = stats.timed_out > 0
            || stats.cancelled > 0
            || stats.late_replies > 0
            || stats.malformed > 0
            || stats.closed_wakeups > 0;
        if let Some(row) = rows.get_mut(plugin) {
            row.bridge = *stats;
        } else if has_displayed_counts {
            rows.insert(
                plugin.clone(),
                PluginCounters {
                    plugin: plugin.clone(),
                    bridge: *stats,
                    ..Default::default()
                },
            );
        }
    }
    rows.into_values().take(MAX_ROWS).collect()
}

#[derive(Debug, Default)]
pub(crate) struct Totals(BTreeMap<String, PluginCounters>);

impl Totals {
    pub(crate) fn add_dispatch(
        &mut self,
        plugin: &str,
        rejected: usize,
        timed_out: usize,
        unavailable: usize,
        abandoned: usize,
        undelivered: usize,
    ) {
        let row = self
            .0
            .entry(plugin.to_owned())
            .or_insert_with(|| PluginCounters {
                plugin: plugin.to_owned(),
                ..Default::default()
            });
        row.rejected = row.rejected.saturating_add(rejected as u64);
        row.timed_out = row.timed_out.saturating_add(timed_out as u64);
        row.lost = row
            .lost
            .saturating_add(unavailable as u64)
            .saturating_add(abandoned as u64)
            .saturating_add(undelivered as u64);
    }

    pub(crate) fn add_inbox(
        &mut self,
        plugin: &str,
        coalesced: usize,
        dropped: usize,
        rejected: usize,
    ) {
        let row = self
            .0
            .entry(plugin.to_owned())
            .or_insert_with(|| PluginCounters {
                plugin: plugin.to_owned(),
                ..Default::default()
            });
        row.coalesced = row.coalesced.saturating_add(coalesced as u64);
        row.queue_drops = row
            .queue_drops
            .saturating_add(dropped as u64)
            .saturating_add(rejected as u64);
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.0.retain(|plugin, _| keep(plugin));
    }

    /// Rows to publish: plugins with any nonzero total or in-flight count,
    /// sorted by id and capped at [`MAX_ROWS`].
    pub(crate) fn rows(&self, in_flight: &BTreeMap<String, usize>) -> Vec<PluginCounters> {
        let mut rows = BTreeMap::new();
        for (plugin, totals) in &self.0 {
            rows.insert(plugin.clone(), totals.clone());
        }
        for (plugin, count) in in_flight {
            rows.entry(plugin.clone())
                .and_modify(|row: &mut PluginCounters| row.in_flight = *count)
                .or_insert_with(|| PluginCounters {
                    plugin: plugin.clone(),
                    in_flight: *count,
                    ..Default::default()
                });
        }
        rows.into_values()
            .filter(|row| {
                row.in_flight > 0
                    || row.rejected > 0
                    || row.timed_out > 0
                    || row.lost > 0
                    || row.queue_drops > 0
            })
            .take(MAX_ROWS)
            .collect()
    }
}

static ROWS: LazyLock<Mutex<Arc<Vec<PluginCounters>>>> =
    LazyLock::new(|| Mutex::new(Arc::new(Vec::new())));
static WRITER: OnceLock<Sender<Arc<Vec<PluginCounters>>>> = OnceLock::new();

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn publish(rows: Vec<PluginCounters>) -> bool {
    let mut published = ROWS.lock().unwrap_or_else(|error| error.into_inner());
    if **published == rows {
        false
    } else {
        *published = Arc::new(rows);
        if let Some(tx) = WRITER.get()
            && let Err(error) = tx.send(Arc::clone(&published))
        {
            tracing::debug!(target: "thegn::plugin", %error, "plugin status snapshot send failed");
        }
        true
    }
}

/// The status-bar segments last published, for the snapshot file.
static SEGMENTS: LazyLock<Mutex<Arc<Vec<thegn_core::plugin_status::PluginStatusSegment>>>> =
    LazyLock::new(|| Mutex::new(Arc::new(Vec::new())));

/// Publish the plugin status-bar segments. Returns whether they changed; an
/// unchanged set writes nothing. The writer thread picks the new set up with
/// the counters it already holds.
pub(crate) fn publish_segments(
    segments: Vec<thegn_core::plugin_status::PluginStatusSegment>,
) -> bool {
    {
        let mut published = SEGMENTS.lock().unwrap_or_else(|error| error.into_inner());
        if **published == segments {
            return false;
        }
        *published = Arc::new(segments);
    }
    if let Some(tx) = WRITER.get()
        && let Err(error) = tx.send(snapshot())
    {
        tracing::debug!(target: "thegn::plugin", %error, "plugin status snapshot send failed");
    }
    true
}

fn segments_snapshot() -> Arc<Vec<thegn_core::plugin_status::PluginStatusSegment>> {
    Arc::clone(&SEGMENTS.lock().unwrap_or_else(|error| error.into_inner()))
}

pub(crate) fn snapshot() -> Arc<Vec<PluginCounters>> {
    Arc::clone(&ROWS.lock().unwrap_or_else(|error| error.into_inner()))
}

pub(crate) fn install_status_writer(state_dir: PathBuf) -> bool {
    let mut installed = false;
    let tx = WRITER.get_or_init(|| {
        let (tx, handle) = spawn_status_writer(state_dir);
        drop(handle);
        installed = true;
        tx
    });
    if installed && let Err(error) = tx.send(snapshot()) {
        tracing::debug!(target: "thegn::plugin", %error, "plugin status snapshot send failed");
    }
    installed
}

fn spawn_status_writer(state_dir: PathBuf) -> (Sender<Arc<Vec<PluginCounters>>>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<Arc<Vec<PluginCounters>>>();
    let handle = thegn_core::thread_name::spawn_named("thegn-plugstat", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let mut rows = Arc::new(Vec::new());
        loop {
            match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(newer) => {
                    rows = newer;
                    while let Ok(newer) = rx.try_recv() {
                        rows = newer;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            if let Err(error) = write_status_file_with(
                &state_dir,
                &rows,
                &segments_snapshot(),
                std::process::id(),
                thegn_core::util::now_ms(),
            ) {
                tracing::debug!(target: "thegn::plugin", %error, "plugin status snapshot not written");
            }
        }
    });
    (tx, handle)
}

#[cfg(test)]
fn write_status_file(
    state_dir: &Path,
    rows: &[PluginCounters],
    pid: u32,
    now_ms: i64,
) -> std::io::Result<()> {
    write_status_file_with(state_dir, rows, &[], pid, now_ms)
}

fn write_status_file_with(
    state_dir: &Path,
    rows: &[PluginCounters],
    segments: &[thegn_core::plugin_status::PluginStatusSegment],
    pid: u32,
    now_ms: i64,
) -> std::io::Result<()> {
    let snapshot = thegn_core::plugin_status::PluginStatusSnapshot {
        schema: thegn_core::plugin_status::STATUS_SCHEMA,
        pid,
        pid_start: crate::platform::proxy_process_start_time(pid),
        pid_boot_id: crate::platform::process_boot_id(),
        published_at_ms: now_ms,
        rows: rows.iter().map(Into::into).collect(),
        segments: segments.to_vec(),
    };
    let bytes = thegn_core::plugin_status::encode(&snapshot)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    crate::daemon::control_publish::ensure_run_dir(state_dir)?
        .write_owner_only_atomic(thegn_core::plugin_status::STATUS_FILE, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_ROWS, PluginCounters, SchedMap, Totals, merge_bridge, merge_sched, merge_sched_from,
        publish, record_sched, record_sched_into, retain_sched, sched_counts, snapshot,
        spawn_status_writer, write_status_file,
    };
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use thegn_core::plugin_status::{BridgeCounts, PluginStatusRow, STATUS_FILE, decode};
    use thegn_svc::plugin::BridgeStats;

    #[test]
    fn totals_accumulate_across_flushes_and_never_drain() {
        let mut totals = Totals::default();
        totals.add_dispatch("a", 1, 2, 3, 4, 5);
        totals.add_dispatch("a", 1, 2, 3, 4, 5);
        totals.add_inbox("a", 7, 1, 2);
        let row = &totals.rows(&BTreeMap::new())[0];
        assert_eq!(row.rejected, 2);
        assert_eq!(row.timed_out, 4);
        assert_eq!(row.lost, 24);
        assert_eq!(row.queue_drops, 3);
        assert_eq!(row.coalesced, 7);
        assert_eq!(totals.rows(&BTreeMap::new())[0].lost, 24);
    }

    #[test]
    fn rows_omit_all_zero_plugins_sort_by_id_and_cap_at_max_rows() {
        let mut totals = Totals::default();
        totals.add_dispatch("z", 0, 0, 0, 0, 0);
        totals.add_inbox("coalesced-only", 1, 0, 0);
        assert!(totals.rows(&BTreeMap::new()).is_empty());
        totals.add_dispatch("b", 1, 0, 0, 0, 0);
        totals.add_dispatch("a", 1, 0, 0, 0, 0);
        assert_eq!(
            totals
                .rows(&BTreeMap::new())
                .iter()
                .map(|row| row.plugin.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );

        let mut many = Totals::default();
        for index in 0..(MAX_ROWS + 10) {
            many.add_dispatch(&format!("plugin-{index:03}"), 1, 0, 0, 0, 0);
        }
        let rows = many.rows(&BTreeMap::new());
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(rows[0].plugin, "plugin-000");
        assert_eq!(rows[MAX_ROWS - 1].plugin, "plugin-063");
    }

    #[test]
    fn rows_carry_in_flight_for_a_plugin_with_no_totals() {
        let totals = Totals::default();
        let mut active = BTreeMap::new();
        active.insert("p".to_owned(), 2);
        assert_eq!(totals.rows(&active)[0].in_flight, 2);
        active.insert("p".to_owned(), 0);
        assert!(totals.rows(&active).is_empty());
    }

    #[test]
    fn retain_drops_uninstalled_plugins() {
        let mut totals = Totals::default();
        totals.add_dispatch("a", 1, 0, 0, 0, 0);
        totals.add_dispatch("b", 1, 0, 0, 0, 0);
        totals.retain(|plugin| plugin == "a");
        assert_eq!(totals.rows(&BTreeMap::new())[0].plugin, "a");
    }

    #[test]
    fn publish_reports_change_only_when_rows_differ() {
        let _guard = super::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let plugin = format!("pub-test-{}", std::process::id());
        let row = PluginCounters {
            plugin: plugin.clone(),
            rejected: 1,
            ..Default::default()
        };
        assert!(publish(vec![row.clone()]));
        assert!(!publish(vec![row.clone()]));
        let changed = PluginCounters {
            rejected: 2,
            ..row.clone()
        };
        assert!(publish(vec![changed.clone()]));
        assert!(snapshot().iter().any(|published| published == &changed));
        publish(Vec::new());
    }

    #[test]
    fn merge_bridge_overlays_counters_and_skips_all_zero_bridges() {
        let rows = vec![PluginCounters {
            plugin: "m".into(),
            rejected: 1,
            ..Default::default()
        }];
        let bridge = BTreeMap::from([
            ("a".into(), BridgeStats::default()),
            (
                "b".into(),
                BridgeStats {
                    timed_out: 2,
                    ..Default::default()
                },
            ),
            (
                "c".into(),
                BridgeStats {
                    timed_out: 1,
                    ..Default::default()
                },
            ),
            (
                "z".into(),
                BridgeStats {
                    calls: 1,
                    ..Default::default()
                },
            ),
        ]);

        let merged = merge_bridge(rows, &bridge);
        assert_eq!(
            merged
                .iter()
                .map(|row| row.plugin.as_str())
                .collect::<Vec<_>>(),
            ["b", "c", "m"]
        );
        assert_eq!(merged[0].bridge.timed_out, 2);
        assert!(!merged.iter().any(|row| row.plugin == "a"));
        assert!(!merged.iter().any(|row| row.plugin == "z"));
    }

    #[test]
    fn merge_bridge_reports_calls_on_an_existing_row_without_failures() {
        // A plugin already has a row (a dispatcher rejection), and its bridge
        // has served calls with no failures. The row must report the real call
        // count, not a zeroed bridge block.
        let rows = vec![PluginCounters {
            plugin: "m".into(),
            rejected: 1,
            ..Default::default()
        }];
        let bridge = BTreeMap::from([(
            "m".into(),
            BridgeStats {
                calls: 3,
                ..Default::default()
            },
        )]);
        let merged = merge_bridge(rows, &bridge);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].rejected, 1);
        assert_eq!(merged[0].bridge.calls, 3);
    }

    #[test]
    fn merge_bridge_caps_at_max_rows() {
        let bridge = (0..(MAX_ROWS + 5))
            .map(|index| {
                (
                    format!("plugin-{index:03}"),
                    BridgeStats {
                        timed_out: 1,
                        ..Default::default()
                    },
                )
            })
            .collect();

        let merged = merge_bridge(Vec::new(), &bridge);
        assert_eq!(merged.len(), MAX_ROWS);
        assert_eq!(merged[0].plugin, "plugin-000");
        assert_eq!(merged[MAX_ROWS - 1].plugin, "plugin-063");
    }

    #[test]
    fn status_row_conversion_copies_every_counter() {
        let counters = PluginCounters {
            plugin: "counter-test".to_owned(),
            in_flight: 1,
            rejected: 2,
            timed_out: 3,
            lost: 4,
            queue_drops: 5,
            coalesced: 6,
            bridge: BridgeStats {
                calls: 7,
                timed_out: 8,
                cancelled: 9,
                late_replies: 10,
                malformed: 11,
                closed_wakeups: 12,
            },
            sched_skipped: 13,
            sched_overloaded: 14,
        };
        let status = PluginStatusRow::from(&counters);
        assert_eq!(status.plugin, "counter-test");
        assert_eq!(status.in_flight, 1);
        assert_eq!(status.rejected, 2);
        assert_eq!(status.timed_out, 3);
        assert_eq!(status.lost, 4);
        assert_eq!(status.queue_drops, 5);
        assert_eq!(status.coalesced, 6);
        assert_eq!(status.sched_skipped, 13);
        assert_eq!(status.sched_overloaded, 14);
        assert_eq!(
            status.bridge,
            BridgeCounts {
                calls: 7,
                timed_out: 8,
                cancelled: 9,
                late_replies: 10,
                malformed: 11,
                closed_wakeups: 12,
            }
        );
    }

    #[test]
    fn status_writer_writes_the_newest_rows_and_exits_when_the_sender_drops() {
        let dir = tempfile::tempdir_in("/tmp").expect("private status tempdir");
        let (tx, handle) = spawn_status_writer(dir.path().to_path_buf());
        for rejected in [1, 4, 9] {
            tx.send(Arc::new(vec![PluginCounters {
                plugin: "newest".to_owned(),
                rejected,
                ..Default::default()
            }]))
            .expect("send status rows");
        }
        drop(tx);
        handle.join().expect("writer thread");

        let bytes =
            std::fs::read(dir.path().join("run").join(STATUS_FILE)).expect("status snapshot file");
        let decoded = decode(&bytes).expect("decode status snapshot");
        assert_eq!(decoded.pid, std::process::id());
        assert_eq!(
            decoded.rows,
            vec![PluginStatusRow {
                plugin: "newest".to_owned(),
                rejected: 9,
                ..Default::default()
            }]
        );
    }

    #[test]
    fn status_file_is_replaced_not_appended() {
        let dir = tempfile::tempdir_in("/tmp").expect("private status tempdir");
        let first = PluginCounters {
            plugin: "first".to_owned(),
            rejected: 1,
            ..Default::default()
        };
        let second = PluginCounters {
            plugin: "second".to_owned(),
            rejected: 2,
            ..Default::default()
        };
        write_status_file(dir.path(), std::slice::from_ref(&first), 7, 10)
            .expect("write initial snapshot");
        write_status_file(dir.path(), std::slice::from_ref(&second), 8, 20)
            .expect("replace snapshot");
        let bytes =
            std::fs::read(dir.path().join("run").join(STATUS_FILE)).expect("status snapshot file");
        let decoded = decode(&bytes).expect("decode status snapshot");
        assert_eq!(decoded.pid, 8);
        assert_eq!(decoded.published_at_ms, 20);
        assert_eq!(decoded.rows, vec![PluginStatusRow::from(&second)]);

        // The writer records its own start identity so the daemon can tell a
        // recycled pid from the publishing UI.
        let own = std::process::id();
        write_status_file(dir.path(), &[], own, 30).expect("write own snapshot");
        let bytes =
            std::fs::read(dir.path().join("run").join(STATUS_FILE)).expect("status snapshot file");
        let decoded = decode(&bytes).expect("decode status snapshot");
        assert_eq!(
            decoded.pid_start,
            crate::platform::proxy_process_start_time(own)
        );
        assert_eq!(decoded.pid_boot_id, crate::platform::process_boot_id());
    }

    #[test]
    fn status_file_refuses_a_symlinked_run_directory_without_touching_target() {
        let dir = tempfile::tempdir_in("/tmp").expect("private status tempdir");
        let target = dir.path().join("target");
        std::fs::create_dir(&target).expect("create status target");
        let run = dir.path().join("run");
        if thegn_core::fsperm::create_symlink(&target, &run, true).is_err() {
            return;
        }

        assert!(write_status_file(dir.path(), &[], 1, 2).is_err());
        assert!(
            std::fs::read_dir(target)
                .expect("read status target")
                .next()
                .is_none()
        );
    }

    #[test]
    fn publish_without_an_installed_writer_still_only_updates_memory() {
        let _guard = super::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(super::WRITER.get().is_none());
        let row = PluginCounters {
            plugin: format!("status-memory-{}", std::process::id()),
            rejected: 1,
            ..Default::default()
        };
        assert!(publish(vec![row.clone()]));
        assert!(!publish(vec![row.clone()]));
        assert!(snapshot().iter().any(|published| published == &row));
        publish(Vec::new());
    }

    #[test]
    fn status_writer_failure_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir_in("/tmp").expect("private status tempdir");
        let state_file = dir.path().join("state-file");
        std::fs::write(&state_file, b"not a directory").expect("create file state path");
        let result = write_status_file(&state_file, &[], 1, 2);
        assert!(result.is_err());
    }

    #[test]
    fn merge_sched_adds_rows_for_sched_only_plugins_sorted_and_capped() {
        let rows = vec![PluginCounters {
            plugin: "m".into(),
            rejected: 1,
            ..Default::default()
        }];
        let sched: SchedMap = BTreeMap::from([
            ("a".to_owned(), (0, 0)),
            ("b".to_owned(), (2, 0)),
            ("m".to_owned(), (0, 3)),
            ("z".to_owned(), (0, 1)),
        ]);
        let merged = merge_sched_from(rows, &sched);
        assert_eq!(
            merged
                .iter()
                .map(|row| row.plugin.as_str())
                .collect::<Vec<_>>(),
            ["b", "m", "z"]
        );
        assert_eq!(
            (merged[0].sched_skipped, merged[0].sched_overloaded),
            (2, 0)
        );
        assert_eq!(merged[1].rejected, 1);
        assert_eq!(
            (merged[1].sched_skipped, merged[1].sched_overloaded),
            (0, 3)
        );
        assert_eq!(
            (merged[2].sched_skipped, merged[2].sched_overloaded),
            (0, 1)
        );

        let many: SchedMap = (0..(MAX_ROWS + 5))
            .map(|index| (format!("plugin-{index:03}"), (1, 0)))
            .collect();
        let merged = merge_sched_from(Vec::new(), &many);
        assert_eq!(merged.len(), MAX_ROWS);
        assert_eq!(merged[0].plugin, "plugin-000");
        assert_eq!(merged[MAX_ROWS - 1].plugin, "plugin-063");
    }

    #[test]
    fn record_sched_past_the_key_cap_ignores_new_keys_but_updates_known_ones() {
        let mut sched = SchedMap::new();
        for index in 0..MAX_ROWS {
            record_sched_into(&mut sched, &format!("plugin-{index:03}"), 1, 0);
        }
        record_sched_into(&mut sched, "late-plugin", 5, 5);
        assert_eq!(sched.len(), MAX_ROWS);
        assert!(!sched.contains_key("late-plugin"));
        record_sched_into(&mut sched, "plugin-000", 4, 2);
        assert_eq!(sched.get("plugin-000"), Some(&(4, 2)));
        assert_eq!(sched.len(), MAX_ROWS);
    }

    #[test]
    fn record_sched_publishes_through_merge_and_retain_prunes() {
        let _guard = super::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let plugin = format!("sched-global-{}", std::process::id());
        record_sched(&plugin, 1, 0);
        record_sched(&plugin, 2, 1);
        assert_eq!(sched_counts(&plugin), Some((2, 1)));
        let merged = merge_sched(Vec::new());
        assert!(merged.iter().any(|row| row.plugin == plugin
            && row.sched_skipped == 2
            && row.sched_overloaded == 1));
        retain_sched(|id| id != plugin);
        assert_eq!(sched_counts(&plugin), None);
        assert!(
            !merge_sched(Vec::new())
                .iter()
                .any(|row| row.plugin == plugin)
        );
    }
}
