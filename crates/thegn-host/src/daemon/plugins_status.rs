//! Read the UI-published plugin counters for the control API.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use thegn_core::plugin_status::{MAX_STATUS_BYTES, STATUS_FILE};
use thegn_svc::control::PluginsStatusReply;

/// Identity-less snapshots remain live only while their writer heartbeat is fresh.
const STATUS_FRESH_MS: i64 = 30_000;

/// Read and validate the UI's published snapshot under `state_dir`.
/// Every failure is represented as `published: false`.
pub(crate) fn read_status(state_dir: &Path) -> PluginsStatusReply {
    read_status_with_segments(state_dir).0
}

/// [`read_status`], with the snapshot's status-bar segments (the `plugins`
/// topic's source). No segments when nothing valid is published.
pub(crate) fn read_status_with_segments(
    state_dir: &Path,
) -> (
    PluginsStatusReply,
    Vec<thegn_core::plugin_status::PluginStatusSegment>,
) {
    let path = super::control_publish::run_dir(state_dir).join(STATUS_FILE);
    let result = (|| {
        let file = thegn_core::fsperm::open_regular_file_nofollow(&path)?;
        let mut bytes = Vec::new();
        file.take((MAX_STATUS_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    })();
    let Ok(bytes) = result else {
        return Default::default();
    };
    let snapshot = match thegn_core::plugin_status::decode(&bytes) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(target: "thegn::plugin", %error, "invalid published plugin status snapshot");
            return Default::default();
        }
    };
    let segments = snapshot.segments;
    let reply = PluginsStatusReply {
        published: true,
        live: publisher_live(
            snapshot.pid,
            snapshot.pid_start,
            snapshot.pid_boot_id.as_deref(),
            snapshot.published_at_ms,
            thegn_core::util::now_ms(),
        ),
        pid: Some(snapshot.pid),
        published_at_ms: Some(snapshot.published_at_ms),
        rows: snapshot.rows,
    };
    (reply, segments)
}

/// Whether the snapshot's publisher is still running. Linux process ticks are
/// compared together with their boot ID. Older snapshots and platforms without
/// a process identity use the writer heartbeat, refreshed every ten seconds.
fn publisher_live(
    pid: u32,
    recorded_start: Option<u64>,
    recorded_boot_id: Option<&str>,
    published_at_ms: i64,
    now_ms: i64,
) -> bool {
    if !crate::platform::pid_alive(i64::from(pid)) {
        return false;
    }
    match (
        recorded_start,
        recorded_boot_id,
        crate::platform::process_boot_id(),
    ) {
        (Some(start), Some(boot_id), Some(current_boot_id)) => recorded_identity_matches(
            Some(start),
            Some(boot_id),
            crate::platform::proxy_process_start_time(pid),
            Some(current_boot_id.as_str()),
        ),
        _ => now_ms >= published_at_ms && now_ms.saturating_sub(published_at_ms) <= STATUS_FRESH_MS,
    }
}

fn recorded_identity_matches(
    recorded_start: Option<u64>,
    recorded_boot_id: Option<&str>,
    current_start: Option<u64>,
    current_boot_id: Option<&str>,
) -> bool {
    matches!(
        (recorded_start, recorded_boot_id, current_start, current_boot_id),
        (Some(recorded), Some(recorded_boot), Some(current), Some(current_boot))
            if recorded == current && recorded_boot == current_boot
    )
}

pub(crate) fn production_state_dir() -> PathBuf {
    thegn_core::util::xdg_state_home().join("thegn")
}

#[cfg(test)]
mod tests {
    use super::{STATUS_FRESH_MS, read_status, recorded_identity_matches};
    use std::path::Path;
    use thegn_core::plugin_status::{
        MAX_STATUS_BYTES, PluginStatusRow, PluginStatusSnapshot, STATUS_FILE, STATUS_SCHEMA,
    };

    fn publish(state_dir: &Path, bytes: &[u8]) {
        let run_dir = super::super::control_publish::run_dir(state_dir);
        thegn_core::fsperm::ensure_private_dir(&run_dir).unwrap();
        thegn_core::fsperm::open_private_dir(&run_dir)
            .unwrap()
            .write_owner_only_atomic(STATUS_FILE, bytes)
            .unwrap();
    }

    fn snapshot(pid: u32) -> PluginStatusSnapshot {
        PluginStatusSnapshot {
            schema: STATUS_SCHEMA,
            pid,
            pid_start: None,
            pid_boot_id: None,
            published_at_ms: thegn_core::util::now_ms(),
            rows: vec![PluginStatusRow {
                plugin: "example".into(),
                in_flight: 2,
                rejected: 3,
                timed_out: 4,
                lost: 5,
                queue_drops: 6,
                coalesced: 7,
                bridge: Default::default(),
                sched_skipped: 8,
                sched_overloaded: 9,
            }],
            segments: Vec::new(),
        }
    }

    #[test]
    fn read_status_returns_unpublished_when_the_file_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(read_status(temp.path()), Default::default());
    }

    #[test]
    fn read_status_decodes_a_published_snapshot_and_flags_a_dead_pid_not_live() {
        let temp = tempfile::tempdir().unwrap();
        let encoded = thegn_core::plugin_status::encode(&snapshot(u32::MAX)).unwrap();
        publish(temp.path(), &encoded);
        let status = read_status(temp.path());
        assert!(status.published);
        assert!(!status.live);
        assert_eq!(status.pid, Some(u32::MAX));
        assert!(status.published_at_ms.is_some());
        assert_eq!(status.rows[0].plugin, "example");

        let current = tempfile::tempdir().unwrap();
        let encoded = thegn_core::plugin_status::encode(&snapshot(std::process::id())).unwrap();
        publish(current.path(), &encoded);
        assert!(read_status(current.path()).live);
    }

    #[test]
    fn read_status_does_not_trust_a_recycled_pid() {
        let pid = std::process::id();
        let (Some(start), Some(boot_id)) = (
            crate::platform::proxy_process_start_time(pid),
            crate::platform::process_boot_id(),
        ) else {
            return;
        };
        // Same live pid, different start identity: the publisher exited and
        // its pid now belongs to an unrelated process.
        let recycled = tempfile::tempdir().unwrap();
        let mut stale = snapshot(pid);
        stale.pid_start = Some(start.wrapping_add(1));
        stale.pid_boot_id = Some(boot_id.clone());
        publish(
            recycled.path(),
            &thegn_core::plugin_status::encode(&stale).unwrap(),
        );
        let status = read_status(recycled.path());
        assert!(status.published);
        assert!(!status.live, "a recycled pid must not read as live");

        let same = tempfile::tempdir().unwrap();
        let mut current = snapshot(pid);
        current.pid_start = Some(start);
        current.pid_boot_id = Some(boot_id.clone());
        publish(
            same.path(),
            &thegn_core::plugin_status::encode(&current).unwrap(),
        );
        assert!(read_status(same.path()).live);

        let old_boot = tempfile::tempdir().unwrap();
        let mut old = snapshot(pid);
        old.pid_start = Some(start);
        old.pid_boot_id = Some(format!("{boot_id}-old"));
        publish(
            old_boot.path(),
            &thegn_core::plugin_status::encode(&old).unwrap(),
        );
        let status = read_status(old_boot.path());
        assert!(!status.live, "start ticks from another boot must not match");
        assert_eq!(status.rows[0].rejected, 3);
    }

    #[test]
    fn read_status_uses_freshness_for_legacy_identityless_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let mut old = snapshot(std::process::id());
        old.pid_start = None;
        old.pid_boot_id = None;
        old.published_at_ms = thegn_core::util::now_ms().saturating_sub(STATUS_FRESH_MS + 1);
        publish(
            temp.path(),
            &thegn_core::plugin_status::encode(&old).unwrap(),
        );
        let status = read_status(temp.path());
        assert!(status.published);
        assert!(!status.live);
        assert_eq!(status.rows[0].rejected, 3);
    }

    #[test]
    fn recorded_start_ticks_from_an_old_boot_do_not_match() {
        assert!(!recorded_identity_matches(
            Some(42),
            Some("old-boot"),
            Some(42),
            Some("current-boot"),
        ));
    }

    #[test]
    fn read_status_refuses_oversized_wrong_schema_and_garbage_files() {
        let oversized = tempfile::tempdir().unwrap();
        publish(oversized.path(), &vec![b'x'; MAX_STATUS_BYTES + 1]);
        let status = read_status(oversized.path());
        assert!(!status.published);
        assert!(status.rows.is_empty());

        let wrong_schema = tempfile::tempdir().unwrap();
        let bytes = serde_json::to_vec(&PluginStatusSnapshot {
            schema: STATUS_SCHEMA + 1,
            ..Default::default()
        })
        .unwrap();
        publish(wrong_schema.path(), &bytes);
        let status = read_status(wrong_schema.path());
        assert!(!status.published);
        assert!(status.rows.is_empty());

        let garbage = tempfile::tempdir().unwrap();
        publish(garbage.path(), b"not json");
        let status = read_status(garbage.path());
        assert!(!status.published);
        assert!(status.rows.is_empty());
    }

    #[test]
    fn read_status_refuses_a_symlinked_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let run_dir = super::super::control_publish::run_dir(temp.path());
        std::fs::create_dir_all(&run_dir).unwrap();
        let target = temp.path().join("outside.json");
        std::fs::write(
            &target,
            thegn_core::plugin_status::encode(&snapshot(1)).unwrap(),
        )
        .unwrap();
        let link = run_dir.join(STATUS_FILE);
        if thegn_core::fsperm::create_symlink(&target, &link, false).is_err() {
            return;
        }
        let status = read_status(temp.path());
        assert!(!status.published);
        assert!(status.rows.is_empty());
    }
}
