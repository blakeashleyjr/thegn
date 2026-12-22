//! The metrics widget's client-side state: what the sidebar section draws.
//!
//! The scrape itself is the service's (`daemon::view_metrics`, published as the
//! `metrics` view topic and folded in by `view_feed::apply_metrics`); this
//! module no longer runs a thread, opens a socket or spawns a collector.

use thegn_core::metrics::MetricSample;

/// One target's latest state.
#[derive(Debug, Clone)]
pub struct MetricTargetState {
    pub name: String,
    pub url: String,
    /// Latest samples (filtered to allowlist).
    pub samples: Vec<MetricSample>,
    /// Health state.
    pub health: MetricHealth,
    /// Error message if unhealthy.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MetricHealth {
    Up,
    Stale,
    Error,
}

/// All targets' latest state.
#[derive(Debug, Clone, Default)]
pub struct MetricsState {
    pub targets: Vec<MetricTargetState>,
}

impl PartialEq for MetricsState {
    fn eq(&self, other: &Self) -> bool {
        self.targets.len() == other.targets.len()
            && self.targets.iter().zip(other.targets.iter()).all(|(a, b)| {
                a.name == b.name
                    && a.url == b.url
                    && a.health == b.health
                    && a.error == b.error
                    && a.samples == b.samples
            })
    }
}

/// Format a float metric value compactly for the sidebar.
///
/// Unit thresholds sit at the rounding boundary of the smaller unit's format,
/// so a value that would print as "1000.0k" (or "1000.00") reads as the next
/// unit instead.
pub fn format_sample_value(value: f64) -> String {
    if value.abs() >= 999_950.0 {
        format!("{:.1}M", value / 1_000_000.0)
    } else if value.abs() >= 999.995 {
        format!("{:.1}k", value / 1_000.0)
    } else if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_state_equality_tracks_sample_values() {
        let a = MetricsState {
            targets: vec![MetricTargetState {
                name: "svc".into(),
                url: "http://127.0.0.1:1/metrics".into(),
                samples: vec![MetricSample {
                    name: "requests".into(),
                    value: 1.0,
                    labels: Default::default(),
                }],
                health: MetricHealth::Up,
                error: None,
            }],
        };
        let mut b = a.clone();
        assert_eq!(a, b);
        b.targets[0].samples[0].value = 2.0;
        assert_ne!(a, b);
    }

    #[test]
    fn format_sample_value_is_sidebar_friendly() {
        assert_eq!(format_sample_value(42.0), "42");
        assert_eq!(format_sample_value(12.25), "12.25");
        assert_eq!(format_sample_value(1_500_000.0), "1.5M");
        assert_eq!(format_sample_value(1_500.0), "1.5k");
        assert_eq!(format_sample_value(-2_500.0), "-2.5k");
    }

    #[test]
    fn format_sample_value_promotes_values_that_round_up_to_the_next_unit() {
        // 999_999 is "1000.0k" at one decimal; it must read as the next unit.
        assert_eq!(format_sample_value(999_999.0), "1.0M");
        assert_eq!(format_sample_value(-999_960.0), "-1.0M");
        assert_eq!(format_sample_value(999.999), "1.0k");
        assert_eq!(format_sample_value(999_940.0), "999.9k");
        assert_eq!(format_sample_value(999.0), "999");
    }
}
