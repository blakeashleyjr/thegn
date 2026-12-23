//! The UI-to-daemon `plugins.status` snapshot: file name, bounded wire types, encode/decode.

use serde::{Deserialize, Serialize};

pub const STATUS_FILE: &str = "plugins-status.json";
pub const STATUS_SCHEMA: u32 = 1;
pub const MAX_STATUS_ROWS: usize = 64;
pub const MAX_STATUS_BYTES: usize = 64 * 1024;
pub const MAX_PLUGIN_ID_BYTES: usize = 128;
/// Most status-bar segments a snapshot carries.
pub const MAX_STATUS_SEGMENTS: usize = 32;
/// Longest segment label, in bytes.
pub const MAX_SEGMENT_LABEL_BYTES: usize = 64;
/// Longest segment text, in bytes.
pub const MAX_SEGMENT_TEXT_BYTES: usize = 160;

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct BridgeCounts {
    pub calls: u64,
    pub timed_out: u64,
    pub cancelled: u64,
    pub late_replies: u64,
    pub malformed: u64,
    pub closed_wakeups: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PluginStatusRow {
    pub plugin: String,
    pub in_flight: u64,
    pub rejected: u64,
    pub timed_out: u64,
    pub lost: u64,
    pub queue_drops: u64,
    pub coalesced: u64,
    pub bridge: BridgeCounts,
    /// Scheduler ticks skipped because the plugin's previous one-shot run was
    /// still in flight. Absent in snapshots written before the field existed.
    #[serde(default)]
    pub sched_skipped: u64,
    /// Scheduler ticks deferred to the next interval because the global
    /// one-shot in-flight cap was reached.
    #[serde(default)]
    pub sched_overloaded: u64,
}

/// One plugin-contributed status-bar segment as the runtime last drew it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PluginStatusSegment {
    pub plugin: String,
    /// The contribution's declared label.
    pub label: String,
    /// The segment's plain text.
    pub text: String,
}

/// `value` cut to at most `max` bytes on a character boundary.
fn clamp_text(value: &str, max: usize) -> String {
    let mut end = value.len().min(max);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PluginStatusSnapshot {
    pub schema: u32,
    pub pid: u32,
    /// Platform process-start identity of `pid` when the snapshot was written
    /// (Linux: `/proc/<pid>/stat` field 22). On Linux, `pid_boot_id` binds the
    /// ticks to one boot so a recycled pid is not reported as the publishing UI.
    /// Absent in snapshots written before the field existed, and on platforms
    /// without a start identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_start: Option<u64>,
    /// Linux boot ID associated with `pid_start`, preventing `/proc` start
    /// ticks from matching a different process after a reboot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_boot_id: Option<String>,
    pub published_at_ms: i64,
    pub rows: Vec<PluginStatusRow>,
    /// Status-bar segments in stable (plugin id, contribution) order. Absent in
    /// snapshots written before the field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<PluginStatusSegment>,
}

/// Clamp a snapshot to the wire bounds and serialise it.
///
/// Empty plugin ids are omitted, ids are truncated on a UTF-8 boundary, the
/// row count is capped, and the schema is set to [`STATUS_SCHEMA`]. Segments
/// of an unnamed plugin are omitted, their label and text are truncated the
/// same way and their count is capped. Counters outrank segments: a snapshot
/// that only fits without its segments is written without them.
pub fn encode(snapshot: &PluginStatusSnapshot) -> Result<Vec<u8>, String> {
    let bounded = PluginStatusSnapshot {
        schema: STATUS_SCHEMA,
        pid: snapshot.pid,
        pid_start: snapshot.pid_start,
        pid_boot_id: snapshot.pid_boot_id.clone(),
        published_at_ms: snapshot.published_at_ms,
        rows: snapshot
            .rows
            .iter()
            .filter_map(|row| {
                if row.plugin.is_empty() {
                    return None;
                }
                let mut end = row.plugin.len().min(MAX_PLUGIN_ID_BYTES);
                while !row.plugin.is_char_boundary(end) {
                    end -= 1;
                }
                Some(PluginStatusRow {
                    plugin: row.plugin[..end].to_owned(),
                    in_flight: row.in_flight,
                    rejected: row.rejected,
                    timed_out: row.timed_out,
                    lost: row.lost,
                    queue_drops: row.queue_drops,
                    coalesced: row.coalesced,
                    bridge: row.bridge,
                    sched_skipped: row.sched_skipped,
                    sched_overloaded: row.sched_overloaded,
                })
            })
            .take(MAX_STATUS_ROWS)
            .collect(),
        segments: snapshot
            .segments
            .iter()
            .filter(|segment| !segment.plugin.is_empty())
            .map(|segment| PluginStatusSegment {
                plugin: clamp_text(&segment.plugin, MAX_PLUGIN_ID_BYTES),
                label: clamp_text(&segment.label, MAX_SEGMENT_LABEL_BYTES),
                text: clamp_text(&segment.text, MAX_SEGMENT_TEXT_BYTES),
            })
            .take(MAX_STATUS_SEGMENTS)
            .collect(),
    };
    let serialize = |snapshot: &PluginStatusSnapshot| {
        serde_json::to_vec(snapshot)
            .map_err(|error| format!("plugin status snapshot is not valid JSON: {error}"))
    };
    let mut bytes = serialize(&bounded)?;
    if bytes.len() > MAX_STATUS_BYTES && !bounded.segments.is_empty() {
        bytes = serialize(&PluginStatusSnapshot {
            segments: Vec::new(),
            ..bounded
        })?;
    }
    if bytes.len() > MAX_STATUS_BYTES {
        return Err(format!(
            "plugin status snapshot is {} bytes (max {MAX_STATUS_BYTES})",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Parse and validate a bounded plugin status snapshot.
pub fn decode(bytes: &[u8]) -> Result<PluginStatusSnapshot, String> {
    if bytes.len() > MAX_STATUS_BYTES {
        return Err(format!(
            "plugin status snapshot is {} bytes (max {MAX_STATUS_BYTES})",
            bytes.len()
        ));
    }
    let snapshot: PluginStatusSnapshot = serde_json::from_slice(bytes)
        .map_err(|error| format!("plugin status snapshot is not valid JSON: {error}"))?;
    if snapshot.schema != STATUS_SCHEMA {
        return Err(format!(
            "plugin status snapshot schema {} is not {STATUS_SCHEMA}",
            snapshot.schema
        ));
    }
    if snapshot.rows.len() > MAX_STATUS_ROWS {
        return Err(format!(
            "plugin status snapshot has {} rows (max {MAX_STATUS_ROWS})",
            snapshot.rows.len()
        ));
    }
    if snapshot
        .rows
        .iter()
        .any(|row| row.plugin.len() > MAX_PLUGIN_ID_BYTES)
    {
        return Err(format!(
            "plugin status snapshot has a plugin id over {MAX_PLUGIN_ID_BYTES} bytes"
        ));
    }
    if snapshot.segments.len() > MAX_STATUS_SEGMENTS {
        return Err(format!(
            "plugin status snapshot has {} segments (max {MAX_STATUS_SEGMENTS})",
            snapshot.segments.len()
        ));
    }
    if snapshot.segments.iter().any(|segment| {
        segment.plugin.len() > MAX_PLUGIN_ID_BYTES
            || segment.label.len() > MAX_SEGMENT_LABEL_BYTES
            || segment.text.len() > MAX_SEGMENT_TEXT_BYTES
    }) {
        return Err("plugin status snapshot has an oversized segment".to_owned());
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::{
        BridgeCounts, MAX_PLUGIN_ID_BYTES, MAX_SEGMENT_LABEL_BYTES, MAX_SEGMENT_TEXT_BYTES,
        MAX_STATUS_BYTES, MAX_STATUS_ROWS, MAX_STATUS_SEGMENTS, PluginStatusRow,
        PluginStatusSegment, PluginStatusSnapshot, STATUS_SCHEMA, decode, encode,
    };

    fn sample_snapshot() -> PluginStatusSnapshot {
        PluginStatusSnapshot {
            schema: STATUS_SCHEMA,
            pid: 42,
            pid_start: Some(99),
            pid_boot_id: Some("test-boot".to_owned()),
            published_at_ms: 1234,
            rows: vec![PluginStatusRow {
                plugin: "example".to_owned(),
                in_flight: 1,
                rejected: 2,
                timed_out: 3,
                lost: 4,
                queue_drops: 5,
                coalesced: 6,
                bridge: BridgeCounts {
                    calls: 7,
                    timed_out: 8,
                    cancelled: 9,
                    late_replies: 10,
                    malformed: 11,
                    closed_wakeups: 12,
                },
                sched_skipped: 13,
                sched_overloaded: 14,
            }],
            segments: vec![PluginStatusSegment {
                plugin: "example".to_owned(),
                label: "Example".to_owned(),
                text: "ready".to_owned(),
            }],
        }
    }

    #[test]
    fn a_snapshot_without_segments_decodes_and_omits_the_field() {
        let mut snapshot = sample_snapshot();
        snapshot.segments.clear();
        let bytes = encode(&snapshot).expect("encode snapshot");
        assert!(
            !String::from_utf8_lossy(&bytes).contains("segments"),
            "an older reader sees the shape it always did"
        );
        assert_eq!(decode(&bytes).expect("decode bytes"), snapshot);
    }

    #[test]
    fn encode_clamps_segments_and_drops_unnamed_ones() {
        let segment = |plugin: &str, text: String| PluginStatusSegment {
            plugin: plugin.to_owned(),
            label: "L".repeat(MAX_SEGMENT_LABEL_BYTES + 9),
            text,
        };
        let mut segments = vec![
            segment("", "unnamed".to_owned()),
            segment(
                "clock",
                format!("{}é", "t".repeat(MAX_SEGMENT_TEXT_BYTES - 1)),
            ),
        ];
        segments.extend((0..MAX_STATUS_SEGMENTS + 4).map(|i| segment("many", i.to_string())));
        let decoded = decode(
            &encode(&PluginStatusSnapshot {
                segments,
                ..Default::default()
            })
            .expect("bounded snapshot"),
        )
        .expect("decode bytes");
        assert_eq!(decoded.segments.len(), MAX_STATUS_SEGMENTS);
        assert_eq!(decoded.segments[0].plugin, "clock");
        assert_eq!(decoded.segments[0].label.len(), MAX_SEGMENT_LABEL_BYTES);
        assert_eq!(
            decoded.segments[0].text,
            "t".repeat(MAX_SEGMENT_TEXT_BYTES - 1),
            "cut on a character boundary"
        );
    }

    #[test]
    fn counters_survive_when_segments_do_not_fit() {
        // Control characters escape to six bytes each, so maximal rows plus
        // such segments overflow; the counters must still be published.
        let rows = maximal_rows();
        let rows_only = encode(&PluginStatusSnapshot {
            rows: rows.clone(),
            ..Default::default()
        })
        .expect("rows alone fit");
        let segments = (0..MAX_STATUS_SEGMENTS)
            .map(|index| PluginStatusSegment {
                plugin: format!("p{index}"),
                label: "l".to_owned(),
                text: "\u{1}".repeat(MAX_SEGMENT_TEXT_BYTES),
            })
            .collect::<Vec<_>>();
        assert!(
            rows_only.len() + MAX_STATUS_SEGMENTS * MAX_SEGMENT_TEXT_BYTES * 6 > MAX_STATUS_BYTES,
            "the fixture must overflow with its segments"
        );
        let decoded = decode(
            &encode(&PluginStatusSnapshot {
                rows,
                segments,
                ..Default::default()
            })
            .expect("falls back to counters only"),
        )
        .expect("decode bytes");
        assert_eq!(decoded.rows.len(), MAX_STATUS_ROWS);
        assert!(decoded.segments.is_empty());
    }

    #[test]
    fn decode_refuses_oversized_segments() {
        let mut snapshot = sample_snapshot();
        snapshot.segments[0].text = "x".repeat(MAX_SEGMENT_TEXT_BYTES + 1);
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        assert!(decode(&bytes).unwrap_err().contains("oversized segment"));
        let mut snapshot = sample_snapshot();
        snapshot.segments = vec![snapshot.segments[0].clone(); MAX_STATUS_SEGMENTS + 1];
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        assert!(decode(&bytes).unwrap_err().contains("segments (max"));
    }

    #[test]
    fn encode_then_decode_round_trips_a_snapshot() {
        let snapshot = sample_snapshot();
        let decoded = decode(&encode(&snapshot).expect("encode snapshot")).expect("decode bytes");
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn encode_clamps_rows_ids_and_schema() {
        let mut rows = (0..70)
            .map(|index| PluginStatusRow {
                plugin: format!("plugin-{index:03}"),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        rows[0].plugin = format!("{}é{}", "a".repeat(127), "b".repeat(171));
        rows[1].plugin.clear();
        let input = PluginStatusSnapshot {
            schema: 99,
            rows,
            ..Default::default()
        };
        let decoded = decode(&encode(&input).expect("bounded snapshot")).expect("decode bytes");
        assert_eq!(decoded.schema, STATUS_SCHEMA);
        assert!(decoded.rows.len() <= MAX_STATUS_ROWS);
        assert!(decoded.rows.iter().all(|row| !row.plugin.is_empty()));
        assert!(
            decoded
                .rows
                .iter()
                .all(|row| row.plugin.len() <= MAX_PLUGIN_ID_BYTES)
        );
        assert_eq!(decoded.rows[0].plugin, "a".repeat(127));
    }

    #[test]
    fn decode_refuses_oversized_wrong_schema_too_many_rows_long_ids_and_garbage() {
        assert_eq!(
            decode(&vec![b' '; MAX_STATUS_BYTES + 1]).unwrap_err(),
            format!(
                "plugin status snapshot is {} bytes (max {MAX_STATUS_BYTES})",
                MAX_STATUS_BYTES + 1
            )
        );
        let wrong_schema = PluginStatusSnapshot {
            schema: STATUS_SCHEMA + 1,
            ..Default::default()
        };
        assert_eq!(
            decode(&serde_json::to_vec(&wrong_schema).expect("serialize wrong schema"))
                .unwrap_err(),
            format!(
                "plugin status snapshot schema {} is not {STATUS_SCHEMA}",
                STATUS_SCHEMA + 1
            )
        );
        let too_many = PluginStatusSnapshot {
            schema: STATUS_SCHEMA,
            rows: (0..=MAX_STATUS_ROWS)
                .map(|index| PluginStatusRow {
                    plugin: format!("p{index}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            decode(&serde_json::to_vec(&too_many).expect("serialize rows")).unwrap_err(),
            format!(
                "plugin status snapshot has {} rows (max {MAX_STATUS_ROWS})",
                MAX_STATUS_ROWS + 1
            )
        );
        let long_id = PluginStatusSnapshot {
            schema: STATUS_SCHEMA,
            rows: vec![PluginStatusRow {
                plugin: "x".repeat(MAX_PLUGIN_ID_BYTES + 1),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            decode(&serde_json::to_vec(&long_id).expect("serialize long id")).unwrap_err(),
            format!("plugin status snapshot has a plugin id over {MAX_PLUGIN_ID_BYTES} bytes")
        );
        let parse_error = serde_json::from_slice::<PluginStatusSnapshot>(b"{")
            .expect_err("incomplete JSON is rejected");
        assert_eq!(
            decode(b"{").unwrap_err(),
            format!("plugin status snapshot is not valid JSON: {parse_error}")
        );
    }

    #[test]
    fn encode_refuses_a_snapshot_over_the_byte_bound() {
        let bytes = encode(&sample_snapshot()).expect("normal snapshot");
        assert!(bytes.len() < MAX_STATUS_BYTES);
        assert!(decode(&vec![b' '; MAX_STATUS_BYTES + 1]).is_err());

        let oversized = PluginStatusSnapshot {
            pid: u32::MAX,
            published_at_ms: i64::MAX,
            rows: (0..MAX_STATUS_ROWS)
                .map(|_| PluginStatusRow {
                    plugin: "\0".repeat(MAX_PLUGIN_ID_BYTES),
                    in_flight: u64::MAX,
                    rejected: u64::MAX,
                    timed_out: u64::MAX,
                    lost: u64::MAX,
                    queue_drops: u64::MAX,
                    coalesced: u64::MAX,
                    bridge: BridgeCounts {
                        calls: u64::MAX,
                        timed_out: u64::MAX,
                        cancelled: u64::MAX,
                        late_replies: u64::MAX,
                        malformed: u64::MAX,
                        closed_wakeups: u64::MAX,
                    },
                    sched_skipped: u64::MAX,
                    sched_overloaded: u64::MAX,
                })
                .collect(),
            ..Default::default()
        };
        let mut encoded_shape = oversized.clone();
        encoded_shape.schema = STATUS_SCHEMA;
        let encoded_len = serde_json::to_vec(&encoded_shape)
            .expect("serialize escaped ids")
            .len();
        assert!(encoded_len > MAX_STATUS_BYTES);
        assert_eq!(
            encode(&oversized).unwrap_err(),
            format!("plugin status snapshot is {encoded_len} bytes (max {MAX_STATUS_BYTES})")
        );
    }

    #[test]
    fn round_trip_keeps_scheduler_counters() {
        let snapshot = sample_snapshot();
        let decoded = decode(&encode(&snapshot).expect("encode snapshot")).expect("decode bytes");
        assert_eq!(decoded.rows[0].sched_skipped, 13);
        assert_eq!(decoded.rows[0].sched_overloaded, 14);
    }

    #[test]
    fn decoding_a_row_without_scheduler_counters_reads_zero() {
        let old = br#"{"schema":1,"pid":3,"published_at_ms":5,"rows":[{"plugin":"old","in_flight":0,"rejected":1,"timed_out":0,"lost":0,"queue_drops":0,"coalesced":0,"bridge":{"calls":0,"timed_out":0,"cancelled":0,"late_replies":0,"malformed":0,"closed_wakeups":0}}]}"#;
        let decoded = decode(old).expect("decode a pre-scheduler snapshot");
        assert_eq!(decoded.rows[0].plugin, "old");
        assert_eq!(decoded.rows[0].rejected, 1);
        assert_eq!(decoded.rows[0].sched_skipped, 0);
        assert_eq!(decoded.rows[0].sched_overloaded, 0);
        assert_eq!(decoded.pid_start, None);
        assert_eq!(decoded.pid_boot_id, None);
    }

    #[test]
    fn round_trip_keeps_the_pid_start_identity() {
        let decoded =
            decode(&encode(&sample_snapshot()).expect("encode snapshot")).expect("decode bytes");
        assert_eq!(decoded.pid_start, Some(99));
        assert_eq!(decoded.pid_boot_id.as_deref(), Some("test-boot"));
    }

    fn maximal_rows() -> Vec<PluginStatusRow> {
        (0..MAX_STATUS_ROWS)
            .map(|index| PluginStatusRow {
                plugin: format!("{index:03}{}", "p".repeat(MAX_PLUGIN_ID_BYTES - 3)),
                in_flight: u64::MAX,
                rejected: u64::MAX,
                timed_out: u64::MAX,
                lost: u64::MAX,
                queue_drops: u64::MAX,
                coalesced: u64::MAX,
                bridge: BridgeCounts {
                    calls: u64::MAX,
                    timed_out: u64::MAX,
                    cancelled: u64::MAX,
                    late_replies: u64::MAX,
                    malformed: u64::MAX,
                    closed_wakeups: u64::MAX,
                },
                sched_skipped: u64::MAX,
                sched_overloaded: u64::MAX,
            })
            .collect()
    }

    #[test]
    fn maximal_rows_with_scheduler_counters_fit_the_byte_bound() {
        let maximal = PluginStatusSnapshot {
            schema: STATUS_SCHEMA,
            pid: u32::MAX,
            pid_start: Some(u64::MAX),
            pid_boot_id: Some("b".repeat(36)),
            published_at_ms: i64::MIN,
            rows: maximal_rows(),
            segments: Vec::new(),
        };
        let bytes = encode(&maximal).expect("64 maximal rows fit the byte bound");
        assert!(bytes.len() <= MAX_STATUS_BYTES);
        let decoded = decode(&bytes).expect("decode maximal snapshot");
        assert_eq!(decoded, maximal);
    }
}
