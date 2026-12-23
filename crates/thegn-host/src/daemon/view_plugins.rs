//! The `plugins` topic: plugin runtime counters and status-bar segments.
//!
//! The body is built from the plugin runtime's published status snapshot
//! (`thegn_core::plugin_status`), the same file `plugins.status` reads, so a
//! client with no plugin runtime of its own (a graphical client, a remote
//! terminal UI) draws the segments from the service.
//!
//! The body has no clock in it (the snapshot's heartbeat stamp is left out), so
//! it changes only when the counters or a segment change, or when the runtime
//! that published them stops: a stopped runtime's segments are dropped rather
//! than shown stale.
//!
//! # Gating
//!
//! Nothing exists until the topic is first built. From then one thread watches
//! the run directory and pokes the topic when it settles (the discipline of
//! `view_db_watch`); it blocks on the watch, and ends when the service is
//! dropped. A runtime that dies writes nothing, so while the topic is
//! subscribed it is also rebuilt every [`LIVENESS_REFRESH`].

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use thegn_core::view::{
    MAX_PLUGIN_SEGMENT_BYTES, MAX_PLUGIN_SEGMENTS, PluginCountersView, PluginSegmentView,
    PluginsView, TopicId, encode_fitting,
};
use thegn_svc::control::PluginsStatusReply;

use super::service::DaemonService;
use super::views::Built;

/// How often a subscribed topic re-checks that the publishing runtime is
/// still running.
pub(crate) const LIVENESS_REFRESH: Duration = Duration::from_secs(30);

/// Services whose watcher was started (at most once each).
static WATCHING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) async fn build(svc: &Arc<DaemonService>) -> Built {
    let state_dir = super::plugins_status::production_state_dir();
    ensure_watching(svc, &state_dir);
    let read = tokio::task::spawn_blocking(move || read(&state_dir)).await;
    match read {
        Ok(view) => {
            let bytes = encode_fitting(view);
            Built::Body(
                String::from_utf8(bytes)
                    .unwrap_or_else(|_| thegn_core::view::TRUNCATED_BODY.to_owned()),
            )
        }
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "plugins topic read did not finish");
            Built::Failed
        }
    }
}

/// Read the published snapshot under `state_dir` into the topic body.
fn read(state_dir: &Path) -> PluginsView {
    let (status, segments) = super::plugins_status::read_status_with_segments(state_dir);
    view(status, segments)
}

/// The topic body for one decoded snapshot. Pure.
fn view(
    status: PluginsStatusReply,
    segments: Vec<thegn_core::plugin_status::PluginStatusSegment>,
) -> PluginsView {
    let truncated = segments.len() > MAX_PLUGIN_SEGMENTS;
    PluginsView {
        published: status.published,
        live: status.live,
        rows: status
            .rows
            .into_iter()
            .map(|row| PluginCountersView {
                plugin: row.plugin,
                in_flight: row.in_flight,
                rejected: row.rejected,
                timed_out: row.timed_out,
                lost: row.lost,
                queue_drops: row.queue_drops,
                coalesced: row.coalesced,
                sched_skipped: row.sched_skipped,
                sched_overloaded: row.sched_overloaded,
            })
            .collect(),
        // A runtime that is gone draws nothing any more.
        segments: if status.live {
            segments
                .into_iter()
                .take(MAX_PLUGIN_SEGMENTS)
                .map(|segment| PluginSegmentView {
                    plugin: segment.plugin,
                    label: segment.label,
                    text: clamp(segment.text),
                })
                .collect()
        } else {
            Vec::new()
        },
        truncated,
    }
}

fn clamp(mut text: String) -> String {
    let mut end = text.len().min(MAX_PLUGIN_SEGMENT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// Start `svc`'s run-directory watcher if it is not running. Idempotent and
/// cheap after the first call.
fn ensure_watching(svc: &Arc<DaemonService>, state_dir: &Path) {
    let id = svc.daemon_id.clone();
    if !WATCHING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id.clone())
    {
        return;
    }
    let dir = super::control_publish::run_dir(state_dir);
    let weak = Arc::downgrade(svc);
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-viewplug", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        // The runtime creates the directory when it first publishes; a
        // service that starts first makes it so there is something to watch.
        if let Err(error) = thegn_core::fsperm::ensure_private_dir(&dir) {
            tracing::debug!(target: "thegn::views", %error, "plugin status directory not created");
        }
        // `catch_up`: a snapshot written between the first build's read and
        // the watch registration raises no event.
        super::view_config::watch_dir_with(&dir, true, || {
            let Some(svc) = weak.upgrade() else {
                return false;
            };
            svc.views.poke(&TopicId::Plugins);
            true
        });
    });
    if let Err(error) = spawned {
        WATCHING
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        tracing::warn!(
            target: "thegn::views",
            %error,
            "plugin status watcher thread not started; the plugins topic follows its refresh"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::plugin_status::{
        PluginStatusRow, PluginStatusSegment, PluginStatusSnapshot, STATUS_FILE, STATUS_SCHEMA,
    };
    use thegn_core::view::ViewData;

    fn publish(state_dir: &Path, pid: u32, segments: Vec<PluginStatusSegment>) {
        let run_dir = super::super::control_publish::run_dir(state_dir);
        thegn_core::fsperm::ensure_private_dir(&run_dir).unwrap();
        let bytes = thegn_core::plugin_status::encode(&PluginStatusSnapshot {
            schema: STATUS_SCHEMA,
            pid,
            pid_start: None,
            pid_boot_id: None,
            published_at_ms: thegn_core::util::now_ms(),
            rows: vec![PluginStatusRow {
                plugin: "clock".into(),
                in_flight: 1,
                sched_skipped: 2,
                ..Default::default()
            }],
            segments,
        })
        .unwrap();
        thegn_core::fsperm::open_private_dir(&run_dir)
            .unwrap()
            .write_owner_only_atomic(STATUS_FILE, &bytes)
            .unwrap();
    }

    fn segment(plugin: &str, text: &str) -> PluginStatusSegment {
        PluginStatusSegment {
            plugin: plugin.into(),
            label: format!("{plugin} label"),
            text: text.into(),
        }
    }

    #[test]
    fn a_live_runtimes_segments_and_counters_reach_the_topic_body() {
        let temp = tempfile::tempdir().unwrap();
        publish(
            temp.path(),
            std::process::id(),
            vec![segment("clock", "12:00"), segment("mail", "3 unread")],
        );
        let view = read(temp.path());
        assert!(view.published && view.live && !view.truncated);
        assert_eq!(view.rows.len(), 1);
        assert_eq!((view.rows[0].in_flight, view.rows[0].sched_skipped), (1, 2));
        let segments: Vec<_> = view
            .segments
            .iter()
            .map(|s| (s.plugin.as_str(), s.label.as_str(), s.text.as_str()))
            .collect();
        assert_eq!(
            segments,
            [
                ("clock", "clock label", "12:00"),
                ("mail", "mail label", "3 unread")
            ]
        );
        // The body is what a subscriber parses for the `plugins` topic.
        let bytes = encode_fitting(view.clone());
        assert_eq!(
            ViewData::parse(&TopicId::Plugins, &bytes),
            Some(ViewData::Plugins(view))
        );
    }

    #[test]
    fn a_stopped_runtime_keeps_its_counters_and_loses_its_segments() {
        let temp = tempfile::tempdir().unwrap();
        publish(temp.path(), u32::MAX, vec![segment("clock", "12:00")]);
        let view = read(temp.path());
        assert!(view.published && !view.live);
        assert_eq!(view.rows.len(), 1);
        assert!(view.segments.is_empty(), "no stale segment is drawn");
    }

    #[test]
    fn nothing_published_is_an_empty_unpublished_body() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(read(temp.path()), PluginsView::default());
    }

    #[test]
    fn the_body_does_not_change_with_the_runtimes_heartbeat() {
        let temp = tempfile::tempdir().unwrap();
        publish(
            temp.path(),
            std::process::id(),
            vec![segment("clock", "12:00")],
        );
        let first = encode_fitting(read(temp.path()));
        // A heartbeat rewrites the file with a newer stamp and the same data.
        std::thread::sleep(Duration::from_millis(5));
        publish(
            temp.path(),
            std::process::id(),
            vec![segment("clock", "12:00")],
        );
        assert_eq!(encode_fitting(read(temp.path())), first);
    }

    #[test]
    fn segment_text_is_cut_on_a_character_boundary() {
        let text = format!("{}é", "x".repeat(MAX_PLUGIN_SEGMENT_BYTES - 1));
        assert_eq!(clamp(text), "x".repeat(MAX_PLUGIN_SEGMENT_BYTES - 1));
        let live = PluginsStatusReply {
            published: true,
            live: true,
            ..Default::default()
        };
        let many = vec![segment("p", "t"); MAX_PLUGIN_SEGMENTS + 1];
        let view = view(live, many);
        assert_eq!(view.segments.len(), MAX_PLUGIN_SEGMENTS);
        assert!(view.truncated);
    }
}
