//! The demo's status-bar topics: a weather reading, a metrics scrape, AI
//! usage and plugin segments, plausible enough to show every chip and every tone.

use crate::net::facts::{
    Health, MetricMeasurement, MetricTarget, MetricsFacts, UsageAccount, UsageFacts, UsageWindow,
    WeatherFacts,
};

/// The demo's weather.
pub fn weather() -> WeatherFacts {
    WeatherFacts {
        place: "Oslo".into(),
        description: "Partly cloudy".into(),
        sky: "partly cloudy".into(),
        temp: 14.0,
        feels_like: 12.0,
        hi: 17.0,
        lo: 8.0,
        imperial: false,
    }
}

/// The demo's metrics: one target down, so the chip shows its warning tone.
pub fn metrics() -> MetricsFacts {
    let t = |name: &str, health, samples| MetricTarget {
        name: name.into(),
        health,
        samples,
        source: format!("http://127.0.0.1:9100/{name}/metrics"),
        error: (health == Health::Stale)
            .then(|| "scrape timed out; showing last good samples".into()),
        measurements: vec![MetricMeasurement {
            name: format!("{name}_up"),
            value: if health == Health::Error { 0.0 } else { 1.0 },
            labels: Vec::new(),
        }],
    };
    MetricsFacts {
        targets: vec![
            t("node", Health::Up, 12),
            t("cache", Health::Up, 4),
            t("queue", Health::Stale, 3),
        ],
        ..MetricsFacts::default()
    }
}

/// The demo's usage at the real clock: see [`usage_at`].
pub fn usage() -> UsageFacts {
    let now_s = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    usage_at(now_s)
}

/// The demo's usage with its windows resetting relative to `now_s` (Unix
/// seconds): a claude account with a 5-hour and a weekly window, a codex
/// account whose 5-hour window is nearly spent and whose weekly one is full
/// (so every bar colour shows), and one account that is not logged in.
pub fn usage_at(now_s: i64) -> UsageFacts {
    let win = |label: &str, used_percent, resets_in_s: i64| UsageWindow {
        label: label.into(),
        used_percent,
        resets_at: Some(now_s + resets_in_s),
    };
    UsageFacts {
        proxy_spend_usd: Some(12.48),
        proxy_spend_requests: Some(143),
        accounts: vec![
            UsageAccount {
                provider: "claude".into(),
                label: "work".into(),
                state: "ok".into(),
                note: None,
                plan: Some("max".into()),
                windows: vec![
                    win("5h", 31.0, 2 * 3600 + 14 * 60),
                    win("weekly", 62.0, 3 * 86_400 + 5 * 3600),
                ],
            },
            UsageAccount {
                provider: "codex".into(),
                label: "home".into(),
                state: "ok".into(),
                note: None,
                plan: Some("pro".into()),
                windows: vec![win("5h", 78.0, 48 * 60), win("7d", 95.0, 5 * 86_400)],
            },
            UsageAccount {
                provider: "antigravity".into(),
                label: "lab".into(),
                state: "unavailable".into(),
                note: Some("not logged in".into()),
                plan: None,
                windows: Vec::new(),
            },
        ],
    }
}

/// The demo's plugin status-bar segments: what a clock and a build-status
/// plugin would contribute.
pub fn plugins() -> crate::net::facts::PluginsFacts {
    let seg = |plugin: &str, label: &str, text: &str| crate::net::facts::PluginSegment {
        plugin: plugin.into(),
        label: label.into(),
        text: text.into(),
    };
    crate::net::facts::PluginsFacts {
        segments: vec![
            seg("demo-clock", "time", "\u{23f1} 09:41"),
            seg("demo-builds", "builds", "builds 3/3 green"),
        ],
    }
}
