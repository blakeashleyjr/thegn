//! Read-only usage overlay state.

use crate::net::facts::{UsageAccount, UsageFacts, UsageWindow};
use crate::surfaces::widgets::{USAGE_CRIT, USAGE_WARN};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageState {
    /// A topic refusal reported by the daemon.
    pub refusal: Option<String>,
    /// How far the body is scrolled, logical px.
    pub scroll: u32,
}

/// A row of the scrolling body. Heights are logical px
/// ([`Row::height`]), so the painter and the key handler agree.
#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    /// A section's overline heading, with its count.
    Section(&'static str, Option<usize>),
    /// The model-proxy spend card.
    Spend,
    /// An account's heading line (its provider, label and plan).
    Account(usize),
    /// One rate-limit window of an account: label, bar, figure, reset.
    Window(usize, usize),
    /// Why an account has no windows.
    Note(usize),
    /// Air between groups.
    Gap,
    /// The body says nothing else.
    Message(&'static str),
}

impl Row {
    /// Logical height.
    pub fn height(&self) -> f32 {
        match self {
            Self::Section(..) => 30.0,
            Self::Spend => 64.0,
            Self::Account(_) => 34.0,
            Self::Window(..) => 34.0,
            Self::Note(_) => 28.0,
            Self::Gap => 14.0,
            Self::Message(_) => 56.0,
        }
    }
}

/// The body's rows for `facts`.
pub fn rows(facts: &UsageFacts) -> Vec<Row> {
    let mut v = vec![
        Row::Section("Model proxy · last 7 days", None),
        Row::Spend,
        Row::Gap,
    ];
    v.push(Row::Section("Accounts", Some(facts.accounts.len())));
    if facts.accounts.is_empty() {
        v.push(Row::Message("No usage accounts are available"));
        return v;
    }
    for (i, account) in facts.accounts.iter().enumerate() {
        v.push(Row::Account(i));
        if account_status(account).is_some() {
            v.push(Row::Note(i));
        }
        v.extend((0..account.windows.len()).map(|j| Row::Window(i, j)));
        v.push(Row::Gap);
    }
    v
}

/// The rows' total logical height.
pub fn content_h(rows: &[Row]) -> f32 {
    rows.iter().map(Row::height).sum()
}

/// How full a window is, as the bar colours it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Plenty left.
    Ok,
    /// Past [`USAGE_WARN`].
    Warn,
    /// Past [`USAGE_CRIT`].
    Critical,
}

/// The level of `used_percent`. The same thresholds colour the status bar's
/// usage chip, so the two never disagree.
pub fn level(used_percent: f32) -> Level {
    if used_percent >= USAGE_CRIT {
        Level::Critical
    } else if used_percent >= USAGE_WARN {
        Level::Warn
    } else {
        Level::Ok
    }
}

/// The share of the limit used, `0.0..=1.0` (what the meter's bar fills).
pub fn fill_fraction(used_percent: f32) -> f32 {
    (used_percent / 100.0).clamp(0.0, 1.0)
}

/// The figure beside the bar: `62%`.
pub fn percent_text(used_percent: f32) -> String {
    format!("{:.0}%", fill_fraction(used_percent) * 100.0)
}

/// `resets in 2h 14m`, from a Unix-seconds reset time. `None` when the
/// provider gave none or it has passed (a window that already reset is not
/// news).
pub fn reset_label(resets_at: Option<i64>, now_ms: u64) -> Option<String> {
    let left = resets_at? - (now_ms / 1000) as i64;
    if left <= 0 {
        return None;
    }
    let (d, h, m) = (left / 86_400, (left % 86_400) / 3600, (left % 3600) / 60);
    let span = match (d, h) {
        (0, 0) => format!("{}m", m.max(1)),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    };
    Some(format!("resets in {span}"))
}

/// The account's heading: `claude · work`.
pub fn heading(account: &UsageAccount) -> String {
    if account.label.is_empty() {
        account.provider.clone()
    } else {
        format!("{} · {}", account.provider, account.label)
    }
}

/// What a screen reader hears for one window: the account, the window, how
/// much is used and how full that is, and when it resets. The bar is drawn;
/// this is its text alternative.
pub fn window_spoken(account: &UsageAccount, w: &UsageWindow, now_ms: u64) -> String {
    let fullness = match level(w.used_percent) {
        Level::Ok => "",
        Level::Warn => ", nearly full",
        Level::Critical => ", almost exhausted",
    };
    let reset = reset_label(w.resets_at, now_ms).map_or(String::new(), |r| format!(", {r}"));
    format!(
        "{}, {} window: {:.0}% used{fullness}{reset}",
        heading(account),
        w.label,
        w.used_percent
    )
}

/// The spend card's figures: the total, and the rest as a caption pair.
/// `None` when the proxy reports no spend.
pub fn spend_figures(facts: &UsageFacts) -> Option<(String, Vec<String>)> {
    let cost = facts.proxy_spend_usd?;
    let mut notes = Vec::new();
    if let Some(n) = facts.proxy_spend_requests {
        notes.push(format!("{n} requests"));
        if n > 0 {
            notes.push(format!("avg ${:.3} / request", cost / n as f64));
        }
    }
    Some((format!("${cost:.2}"), notes))
}

/// Caption for topic freshness and refusal state.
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
            || "Usage data is stale; showing the last saved snapshot".into(),
            |since| {
                format!(
                    "Usage data is stale · {}",
                    crate::surfaces::stale::as_of(Some(since), now_ms)
                )
            },
        ),
        Some(false) => "Usage data is current".into(),
        None => "Usage freshness is not reported by this daemon".into(),
    }
}

pub fn spend_label(facts: &UsageFacts) -> String {
    match (facts.proxy_spend_usd, facts.proxy_spend_requests) {
        (Some(cost), Some(requests)) => {
            format!("Model proxy · ${cost:.2} over 7 days · {requests} requests")
        }
        (Some(cost), None) => format!("Model proxy · ${cost:.2} over 7 days"),
        _ => "Model proxy spend is unavailable".into(),
    }
}

pub fn account_status(account: &UsageAccount) -> Option<String> {
    match account.state.as_str() {
        "loading" => Some("Usage update in progress".into()),
        "unavailable" => Some(
            account
                .note
                .clone()
                .unwrap_or_else(|| "Usage is unavailable".into()),
        ),
        _ if account.windows.is_empty() => Some(
            account
                .note
                .clone()
                .unwrap_or_else(|| "No usage windows are available".into()),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_explains_freshness_and_refusal() {
        assert_eq!(
            status(None, None, 0, None),
            "Usage freshness is not reported by this daemon"
        );
        assert_eq!(status(Some(false), None, 0, None), "Usage data is current");
        assert_eq!(
            status(Some(true), None, 0, None),
            "Usage data is stale; showing the last saved snapshot"
        );
        assert!(status(Some(true), Some(1_000), 61_000, None).contains("stale"));
        assert_eq!(
            status(Some(false), None, 0, Some("pairing cannot read usage")),
            "pairing cannot read usage"
        );
    }

    #[test]
    fn the_body_is_sections_then_each_account_with_its_windows_or_its_reason() {
        let facts = crate::demo::widgets::usage_at(1_800_000_000);
        let rows = rows(&facts);
        assert_eq!(rows[0], Row::Section("Model proxy · last 7 days", None));
        assert_eq!(rows[1], Row::Spend);
        assert!(rows.contains(&Row::Section("Accounts", Some(3))));
        assert!(rows.contains(&Row::Window(0, 1)));
        assert!(rows.contains(&Row::Window(1, 1)));
        assert!(
            rows.contains(&Row::Note(2)),
            "the logged-out account says why"
        );
        assert!(!rows.contains(&Row::Window(2, 0)));
        assert!(content_h(&rows) > 300.0);
        let empty = super::rows(&UsageFacts::default());
        assert!(empty.contains(&Row::Message("No usage accounts are available")));
    }

    #[test]
    fn levels_use_the_status_bars_thresholds() {
        assert_eq!(level(0.0), Level::Ok);
        assert_eq!(level(USAGE_WARN - 0.1), Level::Ok);
        assert_eq!(level(USAGE_WARN), Level::Warn);
        assert_eq!(level(USAGE_CRIT - 0.1), Level::Warn);
        assert_eq!(level(USAGE_CRIT), Level::Critical);
        assert_eq!(level(100.0), Level::Critical);
    }

    #[test]
    fn the_bar_fills_by_the_share_used_and_never_past_the_ends() {
        assert_eq!(fill_fraction(0.0), 0.0);
        assert_eq!(fill_fraction(62.0), 0.62);
        assert_eq!(fill_fraction(140.0), 1.0);
        assert_eq!(fill_fraction(-3.0), 0.0);
        assert_eq!(percent_text(62.4), "62%");
        assert_eq!(percent_text(250.0), "100%");
    }

    #[test]
    fn a_reset_reads_as_a_coarse_countdown_and_a_past_one_says_nothing() {
        let now_ms = 1_000_000_000_000u64;
        let now_s = (now_ms / 1000) as i64;
        assert_eq!(
            reset_label(Some(now_s + 45), now_ms).as_deref(),
            Some("resets in 1m")
        );
        assert_eq!(
            reset_label(Some(now_s + 48 * 60), now_ms).as_deref(),
            Some("resets in 48m")
        );
        assert_eq!(
            reset_label(Some(now_s + 2 * 3600 + 14 * 60), now_ms).as_deref(),
            Some("resets in 2h 14m")
        );
        assert_eq!(
            reset_label(Some(now_s + 3 * 86_400 + 5 * 3600), now_ms).as_deref(),
            Some("resets in 3d 5h")
        );
        assert_eq!(reset_label(Some(now_s - 1), now_ms), None);
        assert_eq!(reset_label(None, now_ms), None);
    }

    #[test]
    fn a_windows_text_alternative_carries_the_figure_the_fullness_and_the_reset() {
        let account = UsageAccount {
            provider: "codex".into(),
            label: "home".into(),
            ..Default::default()
        };
        let w = UsageWindow {
            label: "7d".into(),
            used_percent: 95.0,
            resets_at: Some(1_000_000 + 2 * 3600),
        };
        assert_eq!(
            window_spoken(&account, &w, 1_000_000_000),
            "codex · home, 7d window: 95% used, almost exhausted, resets in 2h 0m"
        );
        let calm = UsageWindow {
            used_percent: 10.0,
            resets_at: None,
            ..w
        };
        assert_eq!(
            window_spoken(&account, &calm, 0),
            "codex · home, 7d window: 10% used"
        );
    }

    #[test]
    fn spend_has_a_total_and_derived_figures_only_when_it_can() {
        let f = UsageFacts {
            proxy_spend_usd: Some(12.48),
            proxy_spend_requests: Some(143),
            ..Default::default()
        };
        let (total, notes) = spend_figures(&f).expect("spend");
        assert_eq!(total, "$12.48");
        assert_eq!(
            notes,
            vec!["143 requests".to_string(), "avg $0.087 / request".into()]
        );
        let no_requests = UsageFacts {
            proxy_spend_usd: Some(1.0),
            ..Default::default()
        };
        assert_eq!(spend_figures(&no_requests).unwrap().1, Vec::<String>::new());
        assert_eq!(spend_figures(&UsageFacts::default()), None);
    }

    #[test]
    fn spend_label_clearly_marks_missing_and_present_rollups() {
        assert_eq!(
            spend_label(&UsageFacts::default()),
            "Model proxy spend is unavailable"
        );
        assert_eq!(
            spend_label(&UsageFacts {
                proxy_spend_usd: Some(12.48),
                proxy_spend_requests: Some(143),
                ..Default::default()
            }),
            "Model proxy · $12.48 over 7 days · 143 requests"
        );
        assert_eq!(
            spend_label(&UsageFacts {
                proxy_spend_usd: Some(0.25),
                ..Default::default()
            }),
            "Model proxy · $0.25 over 7 days"
        );
    }

    #[test]
    fn account_status_explains_loading_and_unavailable_windows() {
        assert_eq!(
            account_status(&UsageAccount {
                state: "loading".into(),
                ..Default::default()
            })
            .as_deref(),
            Some("Usage update in progress")
        );
        assert_eq!(
            account_status(&UsageAccount {
                state: "unavailable".into(),
                note: Some("not logged in".into()),
                ..Default::default()
            })
            .as_deref(),
            Some("not logged in")
        );
        assert_eq!(
            account_status(&UsageAccount {
                state: "ok".into(),
                ..Default::default()
            })
            .as_deref(),
            Some("No usage windows are available")
        );
        assert_eq!(
            account_status(&UsageAccount {
                state: "ok".into(),
                windows: vec![crate::net::facts::UsageWindow {
                    label: "5h".into(),
                    used_percent: 42.0,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            None
        );
    }
}
