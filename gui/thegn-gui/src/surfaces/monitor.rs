//! Read-only metrics and client monitor overlay state.

use crate::net::facts::{Health, MetricMeasurement, MetricsFacts};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Healthy,
    Delayed,
    Failed,
}

pub fn health_signal(health: Health) -> Signal {
    match health {
        Health::Up => Signal::Healthy,
        Health::Stale => Signal::Delayed,
        Health::Error => Signal::Failed,
    }
}

pub fn health_word(health: Health) -> &'static str {
    match health {
        Health::Up => "up",
        Health::Stale => "stale",
        Health::Error => "error",
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitorState {
    /// A topic refusal reported by the daemon.
    pub refusal: Option<String>,
    /// How far the body is scrolled, logical px.
    pub scroll: u32,
}

/// Measurements shown under a target before "+N more".
pub const SAMPLES_SHOWN: usize = 2;
/// Presented frames the frame-cost percentiles need before they are shown.
pub const MIN_COST_SAMPLES: u32 = 30;
/// A frame's budget at 60 Hz, ms: the figure the cost is judged against.
pub const FRAME_BUDGET_MS: f64 = 16.7;

/// A row of the scrolling body. Heights are logical px ([`Row::height`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    /// A section's overline heading, with its count.
    Section(&'static str, Option<usize>),
    /// The targets table's column heads.
    TableHead,
    /// One target: dot, name, status, samples, last seen.
    Target(usize),
    /// Where a target is scraped from.
    Source(usize),
    /// Why its latest scrape failed.
    Error(usize),
    /// One of its latest measurements.
    Sample(usize, usize),
    /// `+N more` measurements not shown.
    MoreSamples(usize, usize),
    /// Air between groups.
    Gap,
    /// The body says nothing else.
    Message(&'static str),
    /// The truncation note.
    Truncated,
    /// One row of the client's stat tiles (`cols` tiles from `first`).
    Tiles(usize, usize),
    /// What the frame figures measure, and when they appear.
    Footnote,
}

impl Row {
    /// Logical height.
    pub fn height(&self) -> f32 {
        match self {
            Self::Section(..) => 30.0,
            Self::TableHead => 24.0,
            Self::Target(_) => 34.0,
            Self::Source(_) | Self::Error(_) => 22.0,
            Self::Sample(..) | Self::MoreSamples(..) => 20.0,
            Self::Gap => 14.0,
            Self::Message(_) => 56.0,
            Self::Truncated => 24.0,
            Self::Tiles(..) => 56.0,
            Self::Footnote => 44.0,
        }
    }
}

/// How many stat tiles the client block has.
pub const TILES: usize = 6;

/// Tiles per row for a body `w_logical` wide: three where they breathe, else two.
pub fn tile_cols(w_logical: f32) -> usize {
    if w_logical >= 440.0 { 3 } else { 2 }
}

/// The body's rows for `facts` (and the client block, laid in `cols` columns).
pub fn rows(facts: Option<&MetricsFacts>, refused: bool, cols: usize) -> Vec<Row> {
    let mut v = Vec::new();
    match facts {
        None => {
            v.push(Row::Section("Service targets", None));
            v.push(Row::Message(if refused {
                "The daemon refused the metrics topic"
            } else {
                "Waiting for the metrics topic"
            }));
        }
        Some(m) if m.targets.is_empty() => {
            v.push(Row::Section("Service targets", Some(0)));
            v.push(Row::Message("No configured metrics targets"));
        }
        Some(m) => {
            v.push(Row::Section("Service targets", Some(m.targets.len())));
            v.push(Row::TableHead);
            for (i, t) in m.targets.iter().enumerate() {
                v.push(Row::Target(i));
                if !t.source.is_empty() {
                    v.push(Row::Source(i));
                }
                if t.error.is_some() {
                    v.push(Row::Error(i));
                }
                let shown = t.measurements.len().min(SAMPLES_SHOWN);
                v.extend((0..shown).map(|j| Row::Sample(i, j)));
                if t.measurements.len() > shown {
                    v.push(Row::MoreSamples(i, t.measurements.len() - shown));
                }
            }
            if m.truncated {
                v.push(Row::Truncated);
            }
        }
    }
    v.push(Row::Gap);
    v.push(Row::Section("This client · frame stats", None));
    let cols = cols.max(1);
    v.extend(
        (0..TILES)
            .step_by(cols)
            .map(|first| Row::Tiles(first, cols)),
    );
    v.push(Row::Footnote);
    v
}

/// The rows' total logical height.
pub fn content_h(rows: &[Row]) -> f32 {
    rows.iter().map(Row::height).sum()
}

/// When a target was last good. The wire carries a health and the topic's
/// own staleness, not a per-target scrape time, so this says what is known:
/// a healthy target in a live topic is current; in a stale topic it is as old
/// as the topic; a target whose last scrape failed shows an earlier one; one
/// that never worked has no time.
pub fn last_seen(
    health: Health,
    topic_stale_since_ms: Option<u64>,
    topic_stale: bool,
    now_ms: u64,
) -> String {
    match health {
        Health::Up if topic_stale => crate::surfaces::stale::as_of(topic_stale_since_ms, now_ms),
        Health::Up => "now".into(),
        Health::Stale => "an earlier scrape".into(),
        Health::Error => "never".into(),
    }
}

/// The frame-cost percentiles as they are shown: `None` until there are
/// [`MIN_COST_SAMPLES`] measured frames (a percentile of a handful of frames,
/// often the very first ones, is not a statistic).
pub fn frame_cost(p50_ms: f64, p99_ms: f64, samples: u32) -> Option<(f64, f64)> {
    (samples >= MIN_COST_SAMPLES).then_some((p50_ms, p99_ms))
}

/// A cost figure as text: `3.25 ms`, or `—` while there is no statistic.
pub fn cost_text(ms: Option<f64>) -> String {
    ms.map_or_else(|| "—".to_string(), |v| format!("{v:.2} ms"))
}

/// What the frame figures measure, and why one may be missing.
pub fn cost_footnote(samples: u32) -> String {
    let basis = "Frame cost is CPU time per presented frame: view rebuild, upload, encode and submit. GPU time is not included.";
    if samples >= MIN_COST_SAMPLES {
        format!("{basis} Median and 99th percentile of the last {samples} frames.")
    } else {
        format!("{basis} Shown after {MIN_COST_SAMPLES} frames; {samples} so far.")
    }
}

pub fn status(
    stale: Option<bool>,
    stale_since_ms: Option<u64>,
    now_ms: u64,
    refusal: Option<&str>,
) -> String {
    if let Some(reason) = refusal {
        return reason.to_owned();
    }
    match stale {
        Some(true) => stale_since_ms.map_or_else(
            || "Metrics data is stale; showing the last saved scrape".into(),
            |since| {
                format!(
                    "Metrics data is stale · {}",
                    crate::surfaces::stale::as_of(Some(since), now_ms)
                )
            },
        ),
        Some(false) => "Metrics data is current".into(),
        None => "Metrics freshness is not reported by this daemon".into(),
    }
}

pub fn measurement_label(m: &MetricMeasurement) -> String {
    let labels = m
        .labels
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(",");
    if labels.is_empty() {
        format!("{} = {:.3}", m.name, m.value)
    } else {
        format!("{}{{{labels}}} = {:.3}", m.name, m.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_explains_freshness_and_refusal() {
        assert_eq!(
            status(None, None, 0, None),
            "Metrics freshness is not reported by this daemon"
        );
        assert_eq!(
            status(Some(false), None, 0, None),
            "Metrics data is current"
        );
        assert_eq!(
            status(Some(true), None, 0, None),
            "Metrics data is stale; showing the last saved scrape"
        );
        assert!(status(Some(true), Some(1_000), 61_000, None).contains("stale"));
        assert_eq!(
            status(Some(false), None, 0, Some("pairing cannot read metrics")),
            "pairing cannot read metrics"
        );
    }

    #[test]
    fn measurement_labels_keep_sample_values_and_labels() {
        assert_eq!(
            measurement_label(&MetricMeasurement {
                name: "process_up".into(),
                value: 1.0,
                ..Default::default()
            }),
            "process_up = 1.000"
        );
        assert_eq!(
            measurement_label(&MetricMeasurement {
                name: "requests_total".into(),
                value: 12.5,
                labels: vec![("route".into(), "/health".into())],
            }),
            "requests_total{route=/health} = 12.500"
        );
    }

    #[test]
    fn the_body_lists_targets_with_their_details_then_the_client_block() {
        let facts = crate::demo::widgets::metrics();
        let r = rows(Some(&facts), false, 3);
        assert_eq!(r[0], Row::Section("Service targets", Some(3)));
        assert_eq!(r[1], Row::TableHead);
        assert!(r.contains(&Row::Target(2)));
        assert!(r.contains(&Row::Source(0)));
        assert!(r.contains(&Row::Error(2)), "the stale target says why");
        assert!(!r.contains(&Row::Error(0)));
        assert!(r.contains(&Row::Sample(0, 0)));
        assert_eq!(
            r.iter().filter(|x| matches!(x, Row::Tiles(..))).count(),
            2,
            "six tiles in three columns are two rows"
        );
        assert_eq!(r.last(), Some(&Row::Footnote));
        let narrow = rows(Some(&facts), false, 2);
        assert_eq!(
            narrow
                .iter()
                .filter(|x| matches!(x, Row::Tiles(..)))
                .count(),
            3
        );
        assert!(content_h(&narrow) > content_h(&r));
    }

    #[test]
    fn empty_refused_and_waiting_bodies_say_so_and_keep_the_client_block() {
        for (facts, refused, want) in [
            (None, true, "The daemon refused the metrics topic"),
            (None, false, "Waiting for the metrics topic"),
            (
                Some(MetricsFacts::default()),
                false,
                "No configured metrics targets",
            ),
        ] {
            let r = rows(facts.as_ref(), refused, 3);
            assert!(r.contains(&Row::Message(want)), "{want}: {r:?}");
            assert_eq!(r.last(), Some(&Row::Footnote));
        }
    }

    #[test]
    fn extra_measurements_collapse_to_a_count() {
        let mut facts = crate::demo::widgets::metrics();
        facts.targets[0].measurements = (0..5)
            .map(|i| MetricMeasurement {
                name: format!("m{i}"),
                ..Default::default()
            })
            .collect();
        let r = rows(Some(&facts), false, 3);
        assert!(r.contains(&Row::Sample(0, SAMPLES_SHOWN - 1)));
        assert!(!r.contains(&Row::Sample(0, SAMPLES_SHOWN)));
        assert!(r.contains(&Row::MoreSamples(0, 5 - SAMPLES_SHOWN)));
    }

    #[test]
    fn last_seen_says_what_is_known_and_no_more() {
        let now = 10 * 60_000;
        assert_eq!(last_seen(Health::Up, None, false, now), "now");
        assert_eq!(
            last_seen(Health::Up, Some(now - 5 * 60_000), true, now),
            "as of 5m ago"
        );
        assert_eq!(
            last_seen(Health::Stale, None, false, now),
            "an earlier scrape"
        );
        assert_eq!(last_seen(Health::Error, None, false, now), "never");
    }

    #[test]
    fn frame_cost_waits_for_a_statistic_and_says_what_it_measures() {
        assert_eq!(frame_cost(18.4, 18.4, 0), None);
        assert_eq!(frame_cost(18.4, 18.4, MIN_COST_SAMPLES - 1), None);
        assert_eq!(frame_cost(3.0, 9.0, MIN_COST_SAMPLES), Some((3.0, 9.0)));
        assert_eq!(cost_text(None), "—");
        assert_eq!(cost_text(Some(3.254)), "3.25 ms");
        let early = cost_footnote(12);
        assert!(
            early.contains("Shown after 30 frames; 12 so far"),
            "{early}"
        );
        assert!(early.contains("GPU time is not included"));
        assert!(cost_footnote(240).contains("last 240 frames"));
    }

    #[test]
    fn tiles_use_three_columns_only_where_there_is_room() {
        assert_eq!(tile_cols(439.0), 2);
        assert_eq!(tile_cols(440.0), 3);
    }

    #[test]
    fn target_health_has_a_clear_word_and_signal() {
        assert_eq!(health_word(Health::Up), "up");
        assert_eq!(health_word(Health::Stale), "stale");
        assert_eq!(health_word(Health::Error), "error");
        assert_eq!(health_signal(Health::Up), Signal::Healthy);
        assert_eq!(health_signal(Health::Stale), Signal::Delayed);
        assert_eq!(health_signal(Health::Error), Signal::Failed);
    }
}
