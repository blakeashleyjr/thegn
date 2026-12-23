//! What the status bar's widgets and the usage/monitor overlays read: the
//! GUI's own copies of `weather`, `metrics`, `usage` and `plugins` view bodies.
//!
//! Like the rest of the chrome data model these are converted from the wire
//! types in exactly one place (`live::views`), so the view never names a
//! daemon type and a change to the wire is a contained edit there. Only the
//! fields needed for those surfaces are kept; the wire DTOs stay in `live`.

/// One weather reading.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WeatherFacts {
    /// The provider's place name (may be empty).
    pub place: String,
    /// The provider's description (`Light rain`); may be empty.
    pub description: String,
    /// The condition class, as a lower-case word (`clear`, `partly cloudy`…).
    pub sky: String,
    /// Temperature, in the reading's units.
    pub temp: f32,
    /// Feels-like temperature.
    pub feels_like: f32,
    /// Today's high.
    pub hi: f32,
    /// Today's low.
    pub lo: f32,
    /// Imperial units (°F, mph) rather than metric.
    pub imperial: bool,
}

/// One plugin-contributed status-bar segment, as the `plugins` topic carries it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PluginSegment {
    /// The contributing plugin's id.
    pub plugin: String,
    /// The contribution's declared label.
    pub label: String,
    /// The plain text it shows now (control characters already removed).
    pub text: String,
}

/// The status-bar part of the `plugins` topic. Segments of a runtime that is
/// no longer live are dropped at the conversion, never shown stale.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginsFacts {
    /// In the daemon's stable (plugin id, contribution) order.
    pub segments: Vec<PluginSegment>,
}

/// A scrape target's health.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Health {
    /// The last scrape worked.
    Up,
    /// The last scrape failed; the samples are an earlier one's.
    Stale,
    /// No scrape has worked.
    #[default]
    Error,
}

/// One scrape target.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetricTarget {
    /// Its name.
    pub name: String,
    /// Its health.
    pub health: Health,
    /// How many samples it holds.
    pub samples: usize,
    /// The collector endpoint or command, when published.
    pub source: String,
    /// Why the latest scrape failed.
    pub error: Option<String>,
    /// The latest allowlisted measurements.
    pub measurements: Vec<MetricMeasurement>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetricMeasurement {
    pub name: String,
    pub value: f64,
    pub labels: Vec<(String, String)>,
}

/// The `metrics` topic.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetricsFacts {
    /// The configured targets.
    pub targets: Vec<MetricTarget>,
    /// The service omitted some targets or measurements from the snapshot.
    pub truncated: bool,
}

/// One rate-limit window of an account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageWindow {
    /// `session`, `weekly`, `5h`…
    pub label: String,
    /// Share of the limit used, `0..=100`.
    pub used_percent: f32,
    /// Unix seconds the window resets at, when the provider says.
    pub resets_at: Option<i64>,
}

/// One tracked account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageAccount {
    /// `claude`, `codex`…
    pub provider: String,
    /// The row's label.
    pub label: String,
    /// `ok`, `loading` or `unavailable` as reported by the service.
    pub state: String,
    /// Why an account has no current windows.
    pub note: Option<String>,
    /// Provider plan tier when known.
    pub plan: Option<String>,
    /// Its windows (empty unless the account's usage is known).
    pub windows: Vec<UsageWindow>,
}

/// The `usage` topic.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageFacts {
    /// The tracked accounts.
    pub accounts: Vec<UsageAccount>,
    /// Model-proxy cost for the published seven-day window, when available.
    pub proxy_spend_usd: Option<f64>,
    /// Requests included in the published spend rollup.
    pub proxy_spend_requests: Option<u64>,
}
