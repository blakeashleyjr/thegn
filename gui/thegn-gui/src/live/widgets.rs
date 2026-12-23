//! The status bar widgets' topics: weather, metrics, usage and plugin
//! segments, from the wire
//! types to the GUI's own (`net::facts`). Part of the chrome adapter: like
//! `views`, this is where the daemon's types are named and nowhere else.

use thegn_proto::view::{
    MetricHealthView, MetricsView, PluginsView, SkyView, UnitsView, UsageStateView, UsageView,
    WeatherReading,
};

use crate::net::facts::{
    Health, MetricMeasurement, MetricTarget, MetricsFacts, PluginSegment, PluginsFacts,
    UsageAccount, UsageFacts, UsageWindow, WeatherFacts,
};

/// The `plugins` topic's status-bar segments. A runtime that is not live
/// shows nothing (its last text would read as current), control characters
/// are removed (the text is plugin-authored), and a segment left blank is
/// dropped rather than drawn as an empty chip.
pub(super) fn plugins_from_wire(v: &PluginsView) -> PluginsFacts {
    if !v.live {
        return PluginsFacts::default();
    }
    let segments = v
        .segments
        .iter()
        .filter_map(|s| {
            let text: String = s.text.chars().filter(|c| !c.is_control()).collect();
            let text = text.trim();
            (!text.is_empty()).then(|| PluginSegment {
                plugin: s.plugin.clone(),
                label: s.label.clone(),
                text: text.to_owned(),
            })
        })
        .collect();
    PluginsFacts { segments }
}

/// The condition word a chip shows for a sky class.
fn sky_word(s: SkyView) -> &'static str {
    match s {
        SkyView::Clear => "clear",
        SkyView::Partly => "partly cloudy",
        SkyView::Cloudy => "cloudy",
        SkyView::Fog => "fog",
        SkyView::Rain => "rain",
        SkyView::Snow => "snow",
        SkyView::Storm => "storm",
        SkyView::Wind => "windy",
        SkyView::Unknown => "",
    }
}

/// One weather reading.
pub(super) fn weather_from_wire(r: &WeatherReading) -> WeatherFacts {
    WeatherFacts {
        place: r.place.clone(),
        description: r.description.clone(),
        sky: sky_word(r.sky).to_string(),
        temp: r.temp,
        feels_like: r.feels_like,
        hi: r.hi,
        lo: r.lo,
        imperial: r.units == UnitsView::Imperial,
    }
}

/// Metrics scrape targets and their bounded allowlisted measurements.
pub(super) fn metrics_from_wire(v: &MetricsView) -> MetricsFacts {
    MetricsFacts {
        targets: v
            .targets
            .iter()
            .map(|t| MetricTarget {
                name: t.name.clone(),
                health: match t.health {
                    MetricHealthView::Up => Health::Up,
                    MetricHealthView::Stale => Health::Stale,
                    MetricHealthView::Error => Health::Error,
                },
                samples: t.samples.len(),
                source: t.url.clone(),
                error: t.error.clone(),
                measurements: t
                    .samples
                    .iter()
                    .map(|sample| MetricMeasurement {
                        name: sample.name.clone(),
                        value: sample.value,
                        labels: sample
                            .labels
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
        truncated: v.truncated,
    }
}

/// AI usage: accounts, windows and the model-proxy spend total.
pub(super) fn usage_from_wire(v: &UsageView) -> UsageFacts {
    UsageFacts {
        proxy_spend_usd: v.proxy_spend.as_ref().map(|s| s.totals.cost_usd),
        proxy_spend_requests: v.proxy_spend.as_ref().map(|s| s.totals.requests),
        accounts: v
            .accounts
            .iter()
            .map(|a| UsageAccount {
                provider: a.provider.clone(),
                label: a.account_label.clone(),
                state: match a.state {
                    UsageStateView::Ok => "ok",
                    UsageStateView::Loading => "loading",
                    UsageStateView::Unavailable => "unavailable",
                }
                .into(),
                note: a.note.clone(),
                plan: a.plan.clone(),
                windows: a
                    .windows
                    .iter()
                    .map(|w| UsageWindow {
                        label: w.label.clone(),
                        used_percent: w.used_percent,
                        resets_at: w.resets_at,
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_proto::view::{
        MetricSampleView, MetricTargetView, UsageAccountView, UsageWindowView,
    };

    #[test]
    fn a_weather_reading_keeps_what_the_chip_shows() {
        let r = WeatherReading {
            place: "Oslo".into(),
            description: "Light rain".into(),
            sky: SkyView::Rain,
            temp: 7.4,
            units: UnitsView::Imperial,
            ..WeatherReading::default()
        };
        let w = weather_from_wire(&r);
        assert_eq!(
            (w.place.as_str(), w.sky.as_str(), w.imperial),
            ("Oslo", "rain", true)
        );
        assert_eq!(w.temp, 7.4);
        assert_eq!(
            weather_from_wire(&WeatherReading::default()).sky,
            "",
            "an unknown sky says nothing"
        );
    }

    #[test]
    fn metric_targets_keep_their_health_and_sample_count() {
        let v = MetricsView {
            targets: vec![
                MetricTargetView {
                    name: "a".into(),
                    url: "http://localhost/metrics".into(),
                    health: MetricHealthView::Up,
                    samples: vec![MetricSampleView {
                        name: "requests_total".into(),
                        value: 12.5,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                MetricTargetView {
                    name: "b".into(),
                    health: MetricHealthView::Stale,
                    ..Default::default()
                },
                MetricTargetView {
                    name: "c".into(),
                    ..Default::default()
                },
            ],
            truncated: true,
        };
        let m = metrics_from_wire(&v);
        let h: Vec<(&str, Health, usize)> = m
            .targets
            .iter()
            .map(|t| (t.name.as_str(), t.health, t.samples))
            .collect();
        assert_eq!(
            h,
            [
                ("a", Health::Up, 1),
                ("b", Health::Stale, 0),
                ("c", Health::Error, 0)
            ]
        );
        assert_eq!(m.targets[0].source, "http://localhost/metrics");
        assert_eq!(m.targets[0].measurements[0].name, "requests_total");
        assert_eq!(m.targets[0].measurements[0].value, 12.5);
        assert!(m.truncated);
    }

    #[test]
    fn usage_keeps_accounts_and_windows() {
        let v = UsageView {
            accounts: vec![
                UsageAccountView {
                    provider: "claude".into(),
                    account_label: "work".into(),
                    state: UsageStateView::Ok,
                    plan: Some("max".into()),
                    windows: vec![UsageWindowView {
                        label: "5h".into(),
                        used_percent: 42.0,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                UsageAccountView {
                    provider: "codex".into(),
                    account_label: "personal".into(),
                    state: UsageStateView::Unavailable,
                    note: Some("not logged in".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let u = usage_from_wire(&v);
        assert_eq!(u.accounts[0].provider, "claude");
        assert_eq!(u.accounts[0].state, "ok");
        assert_eq!(u.accounts[0].plan.as_deref(), Some("max"));
        assert_eq!(u.accounts[1].state, "unavailable");
        assert_eq!(u.accounts[1].note.as_deref(), Some("not logged in"));
        assert_eq!(
            u.accounts[0].windows,
            vec![UsageWindow {
                label: "5h".into(),
                used_percent: 42.0,
                ..UsageWindow::default()
            }]
        );
    }

    #[test]
    fn usage_keeps_proxy_spend_rollup() {
        let v = UsageView {
            proxy_spend: Some(thegn_proto::view::ProxySpendView {
                totals: thegn_proto::view::ProxyAggView {
                    requests: 143,
                    cost_usd: 12.48,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let usage = usage_from_wire(&v);
        assert_eq!(usage.proxy_spend_usd, Some(12.48));
        assert_eq!(usage.proxy_spend_requests, Some(143));
    }
}
