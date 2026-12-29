//! The AI-account usage overlay (V 300): per-account rate-limit windows
//! (session / weekly / …) rendered as usage bars with a `used %` and a "resets
//! in …" countdown — the TUI take on orca's account-usage view. A child module
//! of `detail` (like `ci_drill`) so it reaches the private `DetailOverlay`
//! fields.
//!
//! Opened by `Action::OpenUsage`: the loop paints a loading shell instantly,
//! the service's `usage` topic gathers each harness's local state off-loop
//! (`daemon::view_usage`, `thegn_svc::usage::gather`), and [`apply_usage`] fills
//! the live overlay when the topic's body lands (`view_feed`) — file reads and
//! live fetches never touch the loop.

use super::{
    Cell, DetailContent, DetailOverlay, Placement, RowActs, Section, SectionsDetail, TableSection,
    spacer,
};
use crate::chrome::S;
use crate::seg::Tok;
use thegn_core::config::UsageConfig;
use thegn_core::theme::Hue;
use thegn_core::usage::{AccountUsage, UsageTone};
use thegn_core::usage_view::{self, MetricRow};

/// The overlay title — also the marker [`apply_usage`] uses to recognise a
/// still-open usage overlay when its async payload lands.
const TITLE: &str = "Usage";

/// Bar width (cells) for each window's usage gauge.
const BAR_W: usize = 8;

/// The usage data the overlay lays out: what the `usage` topic carries, in the
/// model's types.
///
/// Carries no token rollup: the overlay takes that from [`TokenRollupView`]
/// separately, because the scan behind it is far slower than a gather and its
/// result arrives on its own schedule.
#[derive(Debug, Clone, Default)]
pub struct UsagePayload {
    /// One entry per tracked account, in display order.
    pub accounts: Vec<AccountUsage>,
    /// Recent history per window, keyed `<account key>#<window label>`, oldest
    /// first — the sparkline and the exhaustion forecast. Read back off-loop
    /// after the samples are written, so the loop never touches the DB.
    pub history: std::collections::BTreeMap<String, Vec<(i64, f32)>>,
}

/// A rollup plus how many transcripts contain omitted data. The count travels
/// with the numbers so the UI can say the total is a floor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRollupView {
    pub rollup: thegn_core::usage_tokens::TokenRollup,
    pub skipped: usize,
}

/// The history key for one window.
pub fn history_key(account_key: &str, window: &str) -> String {
    format!("{account_key}#{window}")
}

/// Overlay width. Wide enough for the identity grid: a credential home like
/// `~/.claude-profiles/regclaude2/.claude` is most of 60 cells on its own, and
/// the home is precisely the field that tells two same-plan accounts apart.
/// `Section::Grid` also only earns its two columns past ~88.
const BOX_COLS: usize = 120;

/// Persist the one-way live-fetch consent only after an explicit yes. The
/// caller runs this on the blocking pool because config writes touch the disk.
pub(crate) fn enable_live_fetch_then(
    config_path: &std::path::Path,
    confirmed: bool,
    request_refresh: impl FnOnce(),
) -> anyhow::Result<()> {
    if !confirmed {
        return Ok(());
    }
    thegn_core::config_write::set_key_checked(
        config_path,
        "usage.allow_network",
        "true",
        |_, written| {
            let normalized = thegn_core::config_compat::normalize(written)
                .map_err(|error| anyhow::anyhow!(error))?;
            toml::from_str::<thegn_core::config::Config>(&normalized.body)
                .map(|_| ())
                .map_err(|error| anyhow::anyhow!(error))
        },
    )?;
    request_refresh();
    Ok(())
}

/// The overlay shell, with whatever content the caller has. Shared by the cold
/// "gathering…" open and the warm open that renders the last poll's data.
fn shell(content: DetailContent, cols: usize, rows: usize) -> DetailOverlay {
    let mut ov = DetailOverlay {
        title: TITLE.to_string(),
        content,
        cols: cols.min(BOX_COLS),
        rows: 5,
        // Centered placement self-positions, so the overlay needs no anchor.
        placement: Placement::Center,
        scroll: 0,
        sel: 0,
        hint: None,
        pending_ci: None,
        monitor_tab: None,
        live_ci: None,
        ci_autofix: None,
        notif: None,
        info_ticket: None,

        screen_cap: None,

        max_rows: usize::MAX,
        info_repo: None,
    };
    ov.rows = ov
        .content_rows()
        .clamp(1, rows.saturating_sub(3).clamp(1, 30));
    ov
}

/// The instant loading shell, opened only when there is nothing cached yet.
pub fn usage_loading(cols: usize, rows: usize) -> DetailOverlay {
    shell(
        DetailContent::Sections(SectionsDetail {
            cursor: None,
            sections: vec![Section::Heading {
                label: "⠋ gathering usage\u{2026}".into(),
                note: None,
            }],
        }),
        cols.saturating_sub(4).min(BOX_COLS),
        rows,
    )
}

/// Build the first frame for opening Usage and report whether an account poll
/// should be scheduled. Disabled opens render their final state immediately.
#[allow(clippy::too_many_arguments)] // Mirrors the live overlay inputs from the model.
pub(crate) fn open_usage(
    accounts: &[AccountUsage],
    history: &std::collections::BTreeMap<String, Vec<(i64, f32)>>,
    tokens: Option<&TokenRollupView>,
    proxy_spend: Option<&thegn_core::proxy::stats::Rollup>,
    cfg: &UsageConfig,
    show_hidden: bool,
    cols: usize,
    rows: usize,
) -> (DetailOverlay, bool) {
    if !cfg.enabled {
        return (
            usage_overlay(
                accounts,
                history,
                tokens,
                proxy_spend,
                cfg,
                show_hidden,
                cols,
                rows,
            ),
            false,
        );
    }
    let overlay = if accounts.is_empty() && proxy_spend.is_none() {
        usage_loading(cols, rows)
    } else {
        usage_overlay(
            accounts,
            history,
            tokens,
            proxy_spend,
            cfg,
            show_hidden,
            cols,
            rows,
        )
    };
    (overlay, true)
}

/// The overlay rendered straight from cached model state — a warm open shows
/// real numbers on the first frame and refreshes underneath, rather than a
/// "gathering…" placeholder for data the loop already has.
///
/// `cfg` carries the **configured** `[usage] warn_percent` / `crit_percent` —
/// the same thresholds the panel section and the statusbar badge tone against,
/// so a window cannot be amber in one surface and green in another.
#[allow(clippy::too_many_arguments)] // One call shape carries all cached overlay data.
pub fn usage_overlay(
    accounts: &[AccountUsage],
    history: &std::collections::BTreeMap<String, Vec<(i64, f32)>>,
    tokens: Option<&TokenRollupView>,
    proxy_spend: Option<&thegn_core::proxy::stats::Rollup>,
    cfg: &UsageConfig,
    show_hidden: bool,
    cols: usize,
    rows: usize,
) -> DetailOverlay {
    let mut visible_cfg = cfg.clone();
    if show_hidden {
        visible_cfg.hidden.clear();
    }
    let payload = UsagePayload {
        accounts: accounts.to_vec(),
        history: history.clone(),
    };
    let (mut sections, actions) = usage_sections_width(
        &payload,
        tokens,
        &visible_cfg,
        cols.saturating_sub(4).min(BOX_COLS),
    );
    if cfg.enabled {
        proxy_spend_sections(proxy_spend, &mut sections);
    }
    shell(
        DetailContent::Sections(SectionsDetail {
            cursor: if actions.is_empty() {
                None
            } else {
                Some(crate::detail::SectionsCursor {
                    table: sections
                        .iter()
                        .position(|s| matches!(s, Section::Table(_)))
                        .unwrap_or(0),
                    rows: actions,
                })
            },
            sections,
        }),
        cols.saturating_sub(4).min(BOX_COLS),
        rows,
    )
}

/// Re-render the live usage overlay from current state, iff the user still has
/// it open. Returns `true` when it did (repaint).
///
/// Called from both producers — the per-account gather and the token rollup —
/// so whichever lands second does not drop what the first delivered.
#[allow(clippy::too_many_arguments)] // one caller (run.rs); mirrors the overlay's inputs
pub fn apply_usage(
    slot: &mut Option<DetailOverlay>,
    accounts: &[AccountUsage],
    history: &std::collections::BTreeMap<String, Vec<(i64, f32)>>,
    tokens: Option<&TokenRollupView>,
    proxy_spend: Option<&thegn_core::proxy::stats::Rollup>,
    cfg: &UsageConfig,
    show_hidden: bool,
    cols: usize,
    rows: usize,
) -> bool {
    if let Some(ov) = slot.as_mut()
        && ov.title == TITLE
    {
        let refreshed = usage_overlay(
            accounts,
            history,
            tokens,
            proxy_spend,
            cfg,
            show_hidden,
            cols,
            rows,
        );
        if let DetailContent::Sections(sections) = refreshed.content {
            ov.set_sections(sections);
        }
        ov.rows = refreshed.rows;
        // Clamp only as far as needed for the refreshed content.
        ov.scroll = ov.scroll.min(ov.scroll_max());
        return true;
    }
    false
}

/// Map a `usage_view` tone to a theme token: green healthy, amber warning, red
/// critical. The severity was already decided — against the caller's
/// **configured** thresholds, by `usage_view::build` — this only picks the
/// colour. Never re-tone a raw percent here: that is how the overlay ended up
/// disagreeing with the panel and the badge (the old hard-wired `usage::tone`).
fn tone_tok(t: UsageTone) -> Tok {
    match t {
        UsageTone::Ok => Tok::Hue(Hue::Green),
        UsageTone::Warn => Tok::Hue(Hue::Amber),
        UsageTone::Crit => Tok::Hue(Hue::Red),
    }
}

#[cfg(test)]
/// The trend row for one window — only when it carries a forecast (the
/// actionable half of the trend; a sparkline with an empty value said nothing)
/// AND the current run has enough history to draw one. The series is
/// `current_run` — the samples since the window's last reset — so a freshly
/// reset window doesn't plot its predecessor's climb. An empty sparkline is
/// worse than no sparkline.
fn trend_row(p: &UsagePayload, r: &MetricRow, stale: bool) -> Option<Section> {
    if r.forecast.is_empty() {
        return None;
    }
    let hist = p.history.get(&r.history_key)?;
    if hist.len() < 2 {
        return None;
    }
    let spark: Vec<f32> = thegn_core::usage::current_run(hist)
        .iter()
        .map(|(_, pct)| *pct)
        .collect();
    if spark.len() < 2 {
        return None;
    }
    Some(Section::Sparkrow {
        // The same padded name the metric row carries, so the spark aligns
        // with the window it continues.
        label: r.name.clone(),
        spark,
        cur: r.forecast.clone(),
        tone: if stale {
            Tok::Slot(S::Dim)
        } else {
            tone_tok(r.tone)
        },
    })
}

/// The host-wide transcript rollup block. Its heading says "host-wide" because
/// these totals genuinely cannot be attributed to an account, and a number
/// sitting under a list of accounts would otherwise read as if they could.
fn token_sections(v: &TokenRollupView) -> Vec<Section> {
    use thegn_core::usage::fmt_tokens;
    let r = &v.rollup;
    if r.records == 0 {
        return Vec::new();
    }
    let note = match v.skipped {
        0 => format!("{} responses", r.records),
        n => format!("{} responses (+{n} incomplete files)", r.records),
    };
    let mut secs = vec![Section::HeadingToned {
        label: "local tokens \u{2014} host-wide, not per account".into(),
        label_tone: Tok::Slot(S::Dim),
        note,
        tone: Tok::Slot(S::Dim),
    }];
    secs.push(Section::Grid {
        cols: 2,
        cells: vec![
            (
                "input".into(),
                fmt_tokens(r.total.input),
                Tok::Slot(S::Text),
            ),
            (
                "output".into(),
                fmt_tokens(r.total.output),
                Tok::Slot(S::Text),
            ),
            (
                "cache read".into(),
                fmt_tokens(r.total.cache_read),
                Tok::Slot(S::Dim),
            ),
            (
                "cache write".into(),
                fmt_tokens(r.total.cache_creation),
                Tok::Slot(S::Dim),
            ),
        ],
    });
    secs
}

#[cfg(test)]
/// Render provider groups in configured order, with actionable account rows.
fn usage_sections(
    p: &UsagePayload,
    tokens: Option<&TokenRollupView>,
    cfg: &UsageConfig,
) -> (Vec<Section>, Vec<RowActs>) {
    usage_sections_width(p, tokens, cfg, BOX_COLS)
}

fn usage_sections_width(
    p: &UsagePayload,
    tokens: Option<&TokenRollupView>,
    cfg: &UsageConfig,
    width: usize,
) -> (Vec<Section>, Vec<RowActs>) {
    if !cfg.enabled {
        return (
            vec![Section::Heading {
                label: "Usage is off ([usage] enabled)".into(),
                note: None,
            }],
            Vec::new(),
        );
    }
    let accounts: Vec<_> = p
        .accounts
        .iter()
        .filter(|account| !thegn_core::usage::account_hidden(&cfg.hidden, account))
        .cloned()
        .collect();
    if accounts.is_empty() {
        if !p.accounts.is_empty() {
            let mut sections = vec![Section::Heading {
                label: "all accounts hidden — press t to show".into(),
                note: None,
            }];
            if !cfg.allow_network {
                sections.push(live_consent_hint());
            }
            return (sections, Vec::new());
        }
        let mut sections = vec![Section::Heading {
            label: if cfg.enabled {
                format!(
                    "No AI accounts found. Searched: {}",
                    cfg.profile_roots.join(", ")
                )
            } else {
                "Usage is off ([usage] enabled)".into()
            },
            note: None,
        }];
        if !cfg.allow_network {
            sections.push(live_consent_hint());
        }
        return (sections, Vec::new());
    }
    let now = thegn_core::util::now();
    // Toned against the **caller's** configured thresholds, never the module
    // defaults — the panel and the badge read the same config.
    let view = usage_view::build(
        &accounts,
        &p.history,
        &usage_view::ViewOpts {
            now,
            warn_percent: cfg.warn_percent,
            crit_percent: cfg.crit_percent,
            // The resting overlay answers the scan question first. Account
            // detail is kept out of the compact row until a selected account
            // is expanded.
            peak_only: true,
        },
    );
    // Hidden accounts are excluded from the overlay: they must not feed the
    // header counts or freshness note either.
    let updated = accounts
        .iter()
        .filter_map(|a| a.fetched_at)
        .max()
        .map(|at| format!("updated {} ago", thegn_core::usage::fmt_age_ago(at, now)))
        .unwrap_or_else(|| "waiting for first fetch".into());
    let reporting = accounts
        .iter()
        .filter(|a| a.state == thegn_core::usage::UsageState::Ok)
        .count();
    let mut secs = vec![Section::Heading {
        label: "Usage".into(),
        note: Some(format!(
            "{reporting} of {} reporting · {updated}",
            accounts.len()
        )),
    }];
    let mut rows = Vec::with_capacity(view.accounts.len());
    let mut actions = Vec::with_capacity(view.accounts.len());
    for a in &view.accounts {
        let raw = p.accounts.iter().find(|raw| raw.key == a.key);
        let provider = raw.map_or("", |raw| raw.provider.as_str());
        let label = raw.and_then(|raw| raw.email.as_deref()).unwrap_or(&a.label);
        let tone = if a.stale {
            Tok::Slot(S::Dim)
        } else {
            a.tone.map(tone_tok).unwrap_or(Tok::Slot(S::Dim))
        };
        let peak = a.rows.first();
        let note = if a.stale {
            let age = a
                .fetched_at
                .map(|at| thegn_core::usage::fmt_age_ago(at, now))
                .unwrap_or_else(|| "unknown".into());
            format!("{} · as of {age} ago", a.note)
        } else {
            a.note.clone()
        };
        let row = if width <= 40 {
            // A 40-column overlay leaves 34 interior cells (margin, border and
            // padding on each side). Gutter + six columns + their separators
            // must fit, or the reset countdown in the last column is clipped.
            let identity = compact_text(&format!("{}:{label}", provider), 7);
            let note = compact_text(&note, 3);
            let (window, bar, percent, reset) = peak.map_or_else(
                || {
                    (
                        "—".to_string(),
                        Cell::Bar(0.0, 3, Tok::Slot(S::Dim)),
                        "—".into(),
                        "—".into(),
                    )
                },
                |peak| {
                    let window = compact_text(window_name_cell(&peak.name).trim(), 6);
                    let reset = peak
                        .resets
                        .strip_prefix("resets in ")
                        .or_else(|| peak.resets.strip_prefix("resets "))
                        .unwrap_or(&peak.resets);
                    (
                        window,
                        Cell::Bar(
                            peak.frac,
                            3,
                            if a.stale {
                                Tok::Slot(S::Dim)
                            } else {
                                tone_tok(peak.tone)
                            },
                        ),
                        peak.pct.clone(),
                        compact_text(reset, 4),
                    )
                },
            );
            vec![
                Cell::Text(identity, tone),
                Cell::Text(note, Tok::Slot(S::Dim)),
                Cell::Text(window, Tok::Slot(S::Dim)),
                bar,
                Cell::Text(
                    percent,
                    if a.stale {
                        Tok::Slot(S::Dim)
                    } else {
                        Tok::Slot(S::Text)
                    },
                ),
                Cell::Text(reset, Tok::Slot(S::Dim)),
            ]
        } else {
            let mut row = vec![
                Cell::Text(provider.to_uppercase(), Tok::Slot(S::Dim)),
                Cell::Text(label.to_string(), tone),
                Cell::Text(note, Tok::Slot(S::Dim)),
            ];
            if let Some(peak) = peak {
                row.extend(metric_cells(peak, a.stale));
            } else {
                row.extend([
                    Cell::Text("—".into(), Tok::Slot(S::Dim)),
                    Cell::Bar(0.0, BAR_W, Tok::Slot(S::Dim)),
                    Cell::Text("—".into(), Tok::Slot(S::Dim)),
                    Cell::Text("—".into(), Tok::Slot(S::Dim)),
                    Cell::Text(String::new(), Tok::Slot(S::Dim)),
                ]);
            }
            row
        };
        rows.push(row);
        actions.push(RowActs {
            id: a.key.clone(),
            enter: None,
            keys: Vec::new(),
        });
    }
    if !cfg.allow_network {
        secs.push(live_consent_hint());
    }
    secs.push(Section::Table(TableSection {
        header: Vec::new(),
        rows,
        sel: Some(0),
    }));
    if let Some(v) = tokens {
        secs.extend(token_sections(v));
    }
    (secs, actions)
}

fn live_consent_hint() -> Section {
    Section::Heading {
        label: "Live fetch is off. Press n to enable [usage] allow_network for Claude and Antigravity windows (uses saved credentials)".into(),
        note: None,
    }
}

fn compact_text(value: &str, max_chars: usize) -> String {
    let mut output = String::new();
    let mut width = 0;
    for ch in value.chars() {
        let ch_width = crate::seg::cells(&ch.to_string());
        if width + ch_width > max_chars {
            break;
        }
        output.push(ch);
        width += ch_width;
    }
    output
}

/// Append the model-proxy rollup to the account view when it has served traffic.
fn proxy_spend_sections(
    spend: Option<&thegn_core::proxy::stats::Rollup>,
    sections: &mut Vec<Section>,
) {
    let Some(spend) = spend.filter(|rollup| rollup.totals.requests > 0) else {
        return;
    };
    if !sections.is_empty() {
        sections.push(spacer());
    }
    sections.push(Section::Heading {
        label: "Model proxy spend, last 7d".into(),
        note: Some(format!(
            "${:.2} · {} req · {} in / {} out",
            spend.totals.cost_usd,
            spend.totals.requests,
            spend.totals.input_tokens,
            spend.totals.output_tokens,
        )),
    });
    for route in spend.by_route.iter().take(3) {
        sections.push(Section::Heading {
            label: route.name.clone(),
            note: Some(format!("${:.2}", route.agg.cost_usd)),
        });
    }
}

/// The metric name without its redundant " window" suffix, re-padded to the
/// view's shared name width so every account's bar and % still line up.
fn window_name_cell(name: &str) -> String {
    let width = crate::seg::cells(name);
    let mut out = name.trim_end().trim_end_matches(" window").to_string();
    for _ in crate::seg::cells(&out)..width {
        out.push(' ');
    }
    out
}

/// One metric row's cells: dim pre-padded name, the gauge, the used %, the
/// reset countdown, and — when the burn rate has an ETA — the forecast in
/// ghost. The name column width comes from the view, so every account's bar
/// and % land in the same column.
fn metric_cells(r: &MetricRow, stale: bool) -> Vec<Cell> {
    let value_tone = if stale {
        Tok::Slot(S::Dim)
    } else {
        Tok::Slot(S::Text)
    };
    vec![
        Cell::Text(window_name_cell(&r.name), Tok::Slot(S::Dim)),
        Cell::Bar(
            r.frac,
            BAR_W,
            if stale {
                Tok::Slot(S::Dim)
            } else {
                tone_tok(r.tone)
            },
        ),
        Cell::Text(r.pct.clone(), value_tone),
        Cell::Text(r.resets.clone(), Tok::Slot(S::Dim)),
        Cell::Text(r.forecast.clone(), Tok::Slot(S::Ghost)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::usage::{UsageReason, UsageWindow};

    fn cfg() -> UsageConfig {
        UsageConfig {
            enabled: true,
            ..UsageConfig::default()
        }
    }

    #[test]
    fn network_consent_writes_only_after_yes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[usage]\nallow_network = false\n").unwrap();

        let mut refreshes = 0;
        enable_live_fetch_then(&path, false, || refreshes += 1).unwrap();
        assert_eq!(refreshes, 0);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("allow_network = false")
        );
        enable_live_fetch_then(&path, true, || refreshes += 1).unwrap();
        assert_eq!(refreshes, 1);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("allow_network = true")
        );
    }

    #[test]
    fn hidden_accounts_are_filtered_until_the_session_override() {
        use thegn_core::usage::UsageWindow;

        let accounts = vec![
            AccountUsage::ok(
                "codex",
                "Work",
                None,
                vec![UsageWindow::new("5h", 12.0, None)],
            ),
            AccountUsage::ok(
                "claude",
                "Test",
                None,
                vec![UsageWindow::new("5h", 90.0, None)],
            ),
        ];
        let cfg = UsageConfig {
            enabled: true,
            hidden: vec!["Test".into(), "Work ".into()],
            ..UsageConfig::default()
        };
        let labels = |show_hidden| {
            let overlay = usage_overlay(
                &accounts,
                &Default::default(),
                None,
                None,
                &cfg,
                show_hidden,
                120,
                40,
            );
            let DetailContent::Sections(detail) = overlay.content else {
                panic!("usage overlay should contain sections");
            };
            detail
                .sections
                .iter()
                .find_map(|section| match section {
                    Section::Table(table) => Some(
                        table
                            .rows
                            .iter()
                            .filter_map(|row| match &row[1] {
                                Cell::Text(label, _) => Some(label.clone()),
                                _ => None,
                            })
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                })
                .unwrap_or_default()
        };
        assert!(!labels(false).contains(&"Test".to_string()));
        assert!(labels(true).contains(&"Test".to_string()));
    }

    #[test]
    fn usage_overlay_renders_model_proxy_spend_and_routes() {
        let spend = thegn_core::proxy::stats::Rollup {
            totals: thegn_core::proxy::stats::Agg {
                requests: 3,
                input_tokens: 12,
                output_tokens: 8,
                cost_usd: 1.25,
                ..Default::default()
            },
            by_route: vec![thegn_core::proxy::stats::NamedAgg {
                name: "review".into(),
                agg: thegn_core::proxy::stats::Agg {
                    cost_usd: 1.25,
                    ..Default::default()
                },
            }],
            ..Default::default()
        };
        let overlay = usage_overlay(
            &[],
            &Default::default(),
            None,
            Some(&spend),
            &cfg(),
            false,
            120,
            40,
        );
        let DetailContent::Sections(detail) = overlay.content else {
            panic!("usage overlay should contain sections");
        };
        assert!(detail.sections.iter().any(|section| {
            matches!(section, Section::Heading { label, note: Some(note) }
                if label == "Model proxy spend, last 7d"
                    && note.contains("$1.25")
                    && note.contains("3 req"))
        }));
        assert!(detail.sections.iter().any(|section| {
            matches!(section, Section::Heading { label, note: Some(note) }
                if label == "review" && note == "$1.25")
        }));
    }

    #[test]
    fn modal_projects_a_profile_admitted_from_the_gathered_root() {
        let temp = tempfile::tempdir().unwrap();
        let profile_root = temp.path().join("profiles");
        let active_home = profile_root.join("active/.claude");
        let discovered_home = profile_root.join("codex/.codex");
        let isolated_codex_home = temp.path().join("codex-home");
        std::fs::create_dir_all(&active_home).unwrap();
        std::fs::create_dir_all(&discovered_home).unwrap();
        std::fs::create_dir_all(&isolated_codex_home).unwrap();
        let claude_marker = thegn_core::account::provider("claude").unwrap().auth_marker;
        let codex_marker = thegn_core::account::provider("codex").unwrap().auth_marker;
        std::fs::write(active_home.join(claude_marker), b"{} ").unwrap();
        std::fs::write(discovered_home.join(codex_marker), b"{} ").unwrap();
        let sessions = discovered_home.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("rollout-1.jsonl"),
            br#"{"timestamp":1800000000,"type":"event_msg","payload":{"type":"token_count","text":"SESSION_CONTENT_SENTINEL","info":{},"rate_limits":{"primary":{"used_percent":12.6,"resets_at":1800001000}}}}"#,
        )
        .unwrap();
        let _env = thegn_core::testenv::IsolatedState::with_env(&[
            ("CLAUDE_CONFIG_DIR", active_home.to_str().unwrap()),
            ("CODEX_HOME", isolated_codex_home.to_str().unwrap()),
        ]);
        let cfg = UsageConfig {
            allow_network: false,
            discover_profiles: true,
            profile_roots: Vec::new(),
            providers: vec!["claude".into(), "codex".into()],
            ..UsageConfig::default()
        };
        assert!(
            cfg.enabled,
            "local quota gathering uses the default-enabled tracker"
        );
        assert!(cfg.statusbar, "the default usage gauge is enabled");
        let accounts = thegn_svc::usage::gather(&cfg);
        assert!(accounts.iter().any(|account| {
            account.provider == "codex"
                && account.home.as_deref() == Some(discovered_home.as_path())
        }));

        let overlay = usage_overlay(
            &accounts,
            &Default::default(),
            None,
            None,
            &cfg,
            false,
            120,
            40,
        );
        let DetailContent::Sections(detail) = overlay.content else {
            panic!("usage overlay should contain sections");
        };
        assert!(
            detail
                .sections
                .iter()
                .any(|section| matches!(section, Section::Table(table)
            if table.rows.iter().any(|row| {
                matches!(&row[1], Cell::Text(label, _) if label == "codex")
                    && matches!(&row[5], Cell::Text(percent, _) if percent.trim() == "13%")
            }) ))
        );
        assert!(!detail.sections.iter().any(|section| matches!(section, Section::Table(table)
            if table.rows.iter().flatten().any(|cell| matches!(cell, Cell::Text(value, _) if value.contains("SESSION_CONTENT_SENTINEL"))))));
    }

    #[test]
    fn empty_and_disabled_states_are_explicit() {
        let (empty, _) = usage_sections(&UsagePayload::default(), None, &cfg());
        assert!(
            matches!(&empty[0], Section::Heading { label, .. } if label.starts_with("No AI accounts found"))
        );
        let mut disabled = cfg();
        disabled.enabled = false;
        let (off, _) = usage_sections(&UsagePayload::default(), None, &disabled);
        assert!(
            matches!(&off[0], Section::Heading { label, .. } if label == "Usage is off ([usage] enabled)")
        );
    }

    #[test]
    fn opening_disabled_usage_renders_off_state_without_scheduling_a_poll() {
        let cfg = UsageConfig {
            enabled: false,
            ..UsageConfig::default()
        };
        let (overlay, schedule_poll) =
            open_usage(&[], &Default::default(), None, None, &cfg, false, 120, 40);
        assert!(!schedule_poll);
        let DetailContent::Sections(detail) = overlay.content else {
            panic!("usage overlay should contain sections");
        };
        assert!(matches!(
            &detail.sections[0],
            Section::Heading { label, .. } if label == "Usage is off ([usage] enabled)"
        ));
    }

    #[test]
    fn opening_default_usage_shows_loading_shell_and_schedules_a_poll() {
        let (overlay, schedule_poll) = open_usage(
            &[],
            &Default::default(),
            None,
            None,
            &UsageConfig::default(),
            false,
            120,
            40,
        );
        assert!(schedule_poll);
        let DetailContent::Sections(detail) = overlay.content else {
            panic!("usage overlay should contain sections");
        };
        assert!(matches!(
            &detail.sections[0],
            Section::Heading { label, .. } if label == "⠋ gathering usage\u{2026}"
        ));
    }

    #[test]
    fn opening_with_cached_proxy_spend_shows_it_without_accounts() {
        let spend = thegn_core::proxy::stats::Rollup {
            totals: thegn_core::proxy::stats::Agg {
                requests: 2,
                cost_usd: 0.75,
                ..Default::default()
            },
            ..Default::default()
        };
        let (overlay, schedule_poll) = open_usage(
            &[],
            &Default::default(),
            None,
            Some(&spend),
            &cfg(),
            false,
            120,
            40,
        );
        assert!(schedule_poll);
        let DetailContent::Sections(detail) = overlay.content else {
            panic!("usage overlay should contain sections");
        };
        assert!(detail.sections.iter().any(|section| {
            matches!(section, Section::Heading { label, note: Some(note) }
                if label == "Model proxy spend, last 7d"
                    && note.contains("$0.75")
                    && note.contains("2 req"))
        }));
    }

    #[test]
    fn disabling_proxy_refresh_clears_spend_from_open_overlay() {
        let spend = thegn_core::proxy::stats::Rollup {
            totals: thegn_core::proxy::stats::Agg {
                requests: 1,
                cost_usd: 0.25,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut slot = Some(usage_overlay(
            &[],
            &Default::default(),
            None,
            Some(&spend),
            &cfg(),
            false,
            120,
            40,
        ));
        // The proxy was disabled: the refresh carries no spend.
        let spend: Option<thegn_core::proxy::stats::Rollup> = None;
        assert!(apply_usage(
            &mut slot,
            &[],
            &Default::default(),
            None,
            spend.as_ref(),
            &cfg(),
            false,
            120,
            40,
        ));
        let DetailContent::Sections(detail) = slot.unwrap().content else {
            panic!("usage overlay should contain sections");
        };
        assert!(!detail.sections.iter().any(|section| {
            matches!(section, Section::Heading { label, .. } if label == "Model proxy spend, last 7d")
        }));
    }

    #[test]
    fn hidden_home_path_with_trailing_slash_or_dot_segments_hides_the_account() {
        let account = AccountUsage::unavailable("claude", "work", "offline")
            .with_home("/accounts/work/.claude");
        for entry in ["/accounts/work/.claude/", "/accounts/x/../work/./.claude"] {
            let mut hidden = cfg();
            hidden.hidden = vec![entry.into()];
            let (sections, _) = usage_sections(
                &UsagePayload {
                    accounts: vec![account.clone()],
                    ..Default::default()
                },
                None,
                &hidden,
            );
            assert!(
                matches!(
                    &sections[0],
                    Section::Heading { label, .. } if label == "all accounts hidden — press t to show"
                ),
                "{entry} must hide the account"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn hidden_home_through_symlinked_parent_hides_the_overlay_account() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("accounts");
        std::fs::create_dir(&target).unwrap();
        let linked = root.path().join("linked");
        symlink(&target, &linked).unwrap();
        let account = AccountUsage::unavailable("claude", "work", "offline")
            .with_home(linked.join("work/.claude"));
        std::fs::create_dir_all(account.home.as_ref().unwrap()).unwrap();
        let mut hidden = cfg();
        hidden.hidden = vec![target.join("work/.claude").to_string_lossy().into_owned()];
        let (sections, _) = usage_sections(
            &UsagePayload {
                accounts: vec![account],
                ..Default::default()
            },
            None,
            &hidden,
        );
        assert!(matches!(
            &sections[0],
            Section::Heading { label, .. } if label == "all accounts hidden — press t to show"
        ));
    }

    #[test]
    fn live_consent_hint_tracks_configuration_once_and_respects_hidden_accounts() {
        let hint = "Live fetch is off. Press n to enable [usage] allow_network for Claude and Antigravity windows (uses saved credentials)";
        let consent_off = AccountUsage::unavailable("antigravity", "personal", "live fetch off")
            .with_reason(UsageReason::ConsentOff, "live fetch off");
        let assert_hint = |sections: &[Section], expected| {
            let hints: Vec<_> = sections
                .iter()
                .filter_map(|section| match section {
                    Section::Heading { label, .. } if label.starts_with("Live fetch is off.") => {
                        Some(label.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(hints.len(), expected);
            if expected == 1 {
                assert_eq!(hints[0], hint);
            }
        };
        let (antigravity, _) = usage_sections(
            &UsagePayload {
                accounts: vec![consent_off.clone()],
                ..Default::default()
            },
            None,
            &cfg(),
        );
        assert_hint(&antigravity, 1);

        let local_claude = AccountUsage::ok("claude", "work", None, Vec::new());
        let (mixed, _) = usage_sections(
            &UsagePayload {
                accounts: vec![local_claude, consent_off.clone()],
                ..Default::default()
            },
            None,
            &cfg(),
        );
        assert_hint(&mixed, 1);

        let codex = AccountUsage::ok("codex", "local", None, Vec::new());
        let (codex_only, _) = usage_sections(
            &UsagePayload {
                accounts: vec![codex],
                ..Default::default()
            },
            None,
            &cfg(),
        );
        assert_hint(&codex_only, 1);
        let (empty, _) = usage_sections(&UsagePayload::default(), None, &cfg());
        assert_hint(&empty, 1);

        let mut network_enabled = cfg();
        network_enabled.allow_network = true;
        let (consented, _) = usage_sections(
            &UsagePayload {
                accounts: vec![consent_off],
                ..Default::default()
            },
            None,
            &network_enabled,
        );
        assert_hint(&consented, 0);

        let mut hidden = cfg();
        hidden.hidden = vec!["personal".into()];
        let (hidden_only, _) = usage_sections(
            &UsagePayload {
                accounts: vec![AccountUsage::unavailable(
                    "antigravity",
                    "personal",
                    "hidden",
                )],
                ..Default::default()
            },
            None,
            &hidden,
        );
        assert_hint(&hidden_only, 1);
    }

    #[test]
    fn windows_use_full_bar_width_and_account_data() {
        let account = AccountUsage::ok(
            "codex",
            "blake",
            Some("Pro".into()),
            vec![thegn_core::usage::UsageWindow::with_len(
                "weekly",
                31.0,
                None,
                Some(10_080),
            )],
        );
        let (sections, _) = usage_sections(
            &UsagePayload {
                accounts: vec![account],
                ..Default::default()
            },
            None,
            &cfg(),
        );
        let table = sections
            .iter()
            .find_map(|s| match s {
                Section::Table(t) => Some(t),
                _ => None,
            })
            .expect("window table");
        assert!(matches!(table.rows[0][4], Cell::Bar(_, BAR_W, _)));
        assert!(matches!(&table.rows[0][1], Cell::Text(label, _) if label == "blake"));
    }

    #[test]
    fn overview_sorts_globally_and_sinks_loading_and_unavailable() {
        use thegn_core::usage::UsageWindow;

        let accounts = vec![
            AccountUsage::unavailable("claude", "failed", "signed out"),
            AccountUsage::ok(
                "claude",
                "healthy low",
                None,
                vec![UsageWindow::new("5h", 20.0, None)],
            ),
            AccountUsage::ok(
                "codex",
                "healthy high",
                None,
                vec![UsageWindow::new("5h", 80.0, None)],
            ),
            {
                let mut a = AccountUsage::unavailable("claude", "stale", "fetch failed");
                a.windows = vec![UsageWindow::new("5h", 99.0, None)];
                a.stale = true;
                a
            },
            AccountUsage::loading("gemini", "loading"),
        ];
        let (sections, _) = usage_sections(
            &UsagePayload {
                accounts,
                ..Default::default()
            },
            None,
            &cfg(),
        );
        let names: Vec<_> = sections
            .iter()
            .find_map(|s| match s {
                Section::Table(t) => Some(
                    t.rows
                        .iter()
                        .filter_map(|row| match &row[1] {
                            Cell::Text(label, _) => Some(label.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        assert_eq!(
            names,
            ["healthy high", "healthy low", "loading", "stale", "failed"]
        );
    }

    #[test]
    fn requested_width_tracks_terminal_width() {
        assert_eq!(usage_loading(120, 30).cols, 116);
        assert_eq!(usage_loading(64, 30).cols, 60);
    }

    #[test]
    fn compact_usage_keeps_a_ready_reset_countdown_visible_with_unavailable_accounts() {
        let now = thegn_core::util::now();
        let accounts = vec![
            AccountUsage::ok(
                "codex",
                "Codex",
                None,
                vec![UsageWindow::with_len(
                    "session",
                    40.0,
                    Some(now + 3600),
                    Some(300),
                )],
            ),
            AccountUsage::unavailable(
                "claude",
                "Claude",
                "Unavailable: token expired while checking the configured account",
            ),
        ];
        let overlay = usage_overlay(
            &accounts,
            &Default::default(),
            None,
            None,
            &cfg(),
            false,
            40,
            8,
        );
        let mut surface = termwiz::surface::Surface::new(40, 8);
        overlay.render(&mut surface, crate::compositor::Rect::full(40, 8));
        let rendered = surface.screen_chars_to_string();
        let DetailContent::Sections(detail) = &overlay.content else {
            panic!("expected sections");
        };
        let reset = detail
            .sections
            .iter()
            .filter_map(|section| match section {
                Section::Table(table) => Some(table),
                _ => None,
            })
            .flat_map(|table| table.rows.iter())
            .filter_map(|row| {
                row.iter().rev().find_map(|cell| match cell {
                    Cell::Text(reset, _) => Some(reset.trim().to_string()),
                    _ => None,
                })
            })
            // Compact rows clip the reset to four characters (`compact_text(reset, 4)`).
            .find(|reset| !reset.is_empty() && reset != "—" && reset.chars().count() <= 4)
            .expect("ready account reset cell");
        assert!(
            rendered.contains(&reset),
            "reset countdown was clipped: {rendered}"
        );
    }

    #[test]
    fn narrow_rows_keep_the_percentage_before_the_reset() {
        let accounts = vec![AccountUsage::ok(
            "codex",
            "build-host-1",
            Some("Pro".into()),
            vec![UsageWindow::with_len("weekly", 95.0, None, Some(10_080))],
        )];
        let narrow = usage_overlay(
            &accounts,
            &Default::default(),
            None,
            None,
            &cfg(),
            false,
            40,
            20,
        );
        let DetailContent::Sections(detail) = narrow.content else {
            panic!("usage overlay should contain sections");
        };
        let Some(Section::Table(table)) = detail
            .sections
            .iter()
            .find(|section| matches!(section, Section::Table(_)))
        else {
            panic!("expected compact account row");
        };
        // 40 columns minus margin, border and padding on both sides.
        assert!(crate::sections::table_cols(table) <= 34);
        assert!(matches!(&table.rows[0][4], Cell::Text(percent, _) if percent.trim() == "95%"));
        assert!(matches!(&table.rows[0][2], Cell::Text(name, _) if name.trim() == "7-day"));

        let normal = usage_overlay(
            &accounts,
            &Default::default(),
            None,
            None,
            &cfg(),
            false,
            120,
            20,
        );
        let DetailContent::Sections(detail) = normal.content else {
            panic!("usage overlay should contain sections");
        };
        assert!(
            detail
                .sections
                .iter()
                .any(|section| matches!(section, Section::Table(table)
            if crate::sections::table_cols(table) <= 116
                && matches!(&table.rows[0][5], Cell::Text(percent, _) if percent.trim() == "95%")))
        );
    }
}

#[cfg(test)]
mod usage_actions_regressions {
    use super::*;
    use thegn_core::usage::{UsageReason, UsageWindow};

    fn cfg() -> UsageConfig {
        UsageConfig {
            enabled: true,
            ..UsageConfig::default()
        }
    }

    fn sections(
        p: &UsagePayload,
        tokens: Option<&TokenRollupView>,
        cfg: &UsageConfig,
    ) -> Vec<Section> {
        usage_sections(p, tokens, cfg).0
    }

    fn payload() -> UsagePayload {
        UsagePayload {
            accounts: vec![
                AccountUsage::ok(
                    "codex",
                    "Codex",
                    Some("plus".into()),
                    vec![
                        UsageWindow::new("session", 20.0, None),
                        UsageWindow::new("weekly", 95.0, None),
                    ],
                ),
                AccountUsage::unavailable("claude", "Claude", "network off"),
            ],
            ..Default::default()
        }
    }

    /// Re-render an open overlay from a payload, as the loop does.
    fn apply(slot: &mut Option<DetailOverlay>, p: &UsagePayload) -> bool {
        apply_usage(
            slot,
            &p.accounts,
            &p.history,
            None,
            None,
            &cfg(),
            false,
            120,
            40,
        )
    }

    #[test]
    fn loading_then_fill_swaps_content_in_place() {
        let mut slot = Some(usage_loading(120, 40));
        assert_eq!(slot.as_ref().unwrap().title, TITLE);
        assert!(apply(&mut slot, &payload()));
        let ov = slot.unwrap();
        let DetailContent::Sections(d) = &ov.content else {
            panic!("expected sections");
        };
        assert!(matches!(&d.sections[0], Section::Heading { label, .. } if label == "Usage"));
        let Section::Table(t) = d
            .sections
            .iter()
            .find(|s| matches!(s, Section::Table(_)))
            .unwrap()
        else {
            panic!("expected a window table");
        };
        assert_eq!(t.rows.len(), 2);
        assert!(matches!(t.rows[0][4], Cell::Bar(..)));
        assert!(matches!(&t.rows[1][1], Cell::Text(label, _) if label == "Claude"));
    }

    #[test]
    fn fill_ignores_other_overlays() {
        // A different overlay (e.g. a CI drill) must not be clobbered by a late
        // usage payload.
        let mut ov = usage_loading(80, 24);
        ov.title = "CI \u{25b8} something".into();
        let mut slot = Some(ov);
        assert!(!apply(&mut slot, &payload()));
        // And an empty slot (user closed it) is a no-op.
        let mut none = None;
        assert!(!apply(&mut none, &payload()));
    }

    #[test]
    fn refresh_clamps_scroll_when_the_content_shrinks() {
        let accounts = (0..12)
            .map(|index| {
                AccountUsage::ok(
                    &format!("codex-{index}"),
                    &format!("Codex {index}"),
                    Some("plus".into()),
                    vec![UsageWindow::new("session", 20.0, None)],
                )
            })
            .collect::<Vec<_>>();
        let mut slot = Some(usage_overlay(
            &accounts,
            &Default::default(),
            None,
            None,
            &cfg(),
            false,
            40,
            8,
        ));
        slot.as_mut().unwrap().scroll = usize::MAX;

        assert!(apply_usage(
            &mut slot,
            &[],
            &Default::default(),
            None,
            None,
            &cfg(),
            false,
            40,
            8,
        ));
        assert_eq!(slot.as_ref().unwrap().scroll, 0);
    }

    #[test]
    fn empty_accounts_shows_a_note() {
        let secs = sections(&UsagePayload::default(), None, &cfg());
        assert!(matches!(
            &secs[0],
            Section::Heading { label, .. } if label.starts_with("No AI accounts found.")
        ));
        // Live fetch is off by default, which the consent hint says once.
        assert_eq!(secs.len(), 2);
        assert!(matches!(
            &secs[1],
            Section::Heading { label, .. } if label.starts_with("Live fetch is off.")
        ));
    }

    #[test]
    fn signed_out_codex_row_shows_the_login_note_with_its_home() {
        let account = AccountUsage::unavailable("codex", "pipeline", "compat")
            .with_home("/homes/pipeline")
            .with_reason(thegn_core::usage::UsageReason::SignedOut, "compat");
        let sections = sections(
            &UsagePayload {
                accounts: vec![account],
                ..Default::default()
            },
            None,
            &cfg(),
        );
        assert!(
            sections
                .iter()
                .any(|section| matches!(section, Section::Table(table)
            if matches!(&table.rows[0][2], Cell::Text(note, _)
                if note == "signed out — run `codex login` (CODEX_HOME=/homes/pipeline)")))
        );
    }

    #[test]
    fn stale_windows_are_dim_and_show_their_last_good_age() {
        let now = thegn_core::util::now();
        let mut stale = AccountUsage::unavailable("claude", "Work", "fetch failed");
        stale.windows = vec![UsageWindow::new("5h", 95.0, None)];
        stale.fetched_at = Some(now - 7_200);
        stale.stale = true;
        let sections = sections(
            &UsagePayload {
                accounts: vec![stale],
                ..Default::default()
            },
            None,
            &cfg(),
        );
        assert!(
            sections
                .iter()
                .any(|section| matches!(section, Section::Table(table)
            if matches!(&table.rows[0][2], Cell::Text(note, _) if note.contains("as of 2h ago")) ))
        );
        let Some(Section::Table(table)) = sections
            .iter()
            .find(|section| matches!(section, Section::Table(_)))
        else {
            panic!("stale account should retain its window table");
        };
        assert!(matches!(
            table.rows[0][4],
            Cell::Bar(_, _, Tok::Slot(S::Dim))
        ));
    }

    #[test]
    fn worst_account_leads_with_a_loud_label_and_unavailable_sinks() {
        // One account over crit_percent, one healthy, one unavailable.
        let p = UsagePayload {
            accounts: vec![
                AccountUsage::ok("low", "Low", None, vec![UsageWindow::new("5h", 10.0, None)]),
                AccountUsage::ok(
                    "crit",
                    "Crit",
                    Some("max".into()),
                    vec![UsageWindow::new("weekly", 95.0, None)],
                ),
                AccountUsage::unavailable("dead", "Dead", "token expired"),
            ],
            ..Default::default()
        };
        let secs = sections(&p, None, &cfg());
        let toned: Vec<(&str, Tok)> = secs
            .iter()
            .find_map(|s| match s {
                Section::Table(t) => Some(
                    t.rows
                        .iter()
                        .filter_map(|row| match &row[1] {
                            Cell::Text(label, tone) => Some((label.as_str(), *tone)),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        assert!(
            toned
                .iter()
                .any(|(label, tone)| *label == "Crit" && *tone == Tok::Hue(Hue::Red))
        );
        assert!(toned.iter().any(|(label, _)| *label == "Low"));
        assert!(
            toned
                .iter()
                .any(|(label, tone)| *label == "Dead" && *tone == Tok::Slot(S::Dim))
        );
    }

    #[test]
    fn name_column_width_is_shared_across_accounts() {
        // Differently-wide window names ("5-hour window" vs "7-day window");
        // both tables' name cells must come out one shared width so the bars
        // and percentages line up down the overlay.
        let p = UsagePayload {
            accounts: vec![
                AccountUsage::ok(
                    "a",
                    "A",
                    None,
                    vec![UsageWindow::with_len("5h", 10.0, None, Some(300))],
                ),
                AccountUsage::ok(
                    "b",
                    "B",
                    None,
                    vec![UsageWindow::with_len("weekly", 50.0, None, Some(10_080))],
                ),
            ],
            ..Default::default()
        };
        let secs = sections(&p, None, &cfg());
        let widths: Vec<usize> = secs
            .iter()
            .filter_map(|s| match s {
                Section::Table(t) => Some(t.rows.iter().filter_map(|r| match &r[3] {
                    Cell::Text(s, _) => Some(crate::seg::cells(s)),
                    _ => None,
                })),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(widths, [13, 13], "every name padded to the shared width");
    }

    #[test]
    fn forecastless_window_does_not_get_a_sparkrow() {
        let now = thegn_core::util::now();
        let mut p = UsagePayload::default();
        // Account A: two windows — one whose burn projects an ETA (rising
        // samples ten minutes apart, reset far off) and one that is falling,
        // so it has history but NO forecast.
        p.accounts.push(AccountUsage::ok(
            "a",
            "A",
            Some("max".into()),
            vec![
                UsageWindow::with_len("5h", 70.0, Some(now + 86_400), Some(300)),
                UsageWindow::with_len("weekly", 50.0, Some(now + 86_400), Some(10_080)),
            ],
        ));
        p.accounts.push(AccountUsage::unavailable("b", "B", "off"));
        p.history
            .insert(history_key("a", "5h"), vec![(now - 600, 10.0), (now, 30.0)]);
        p.history.insert(
            history_key("a", "weekly"),
            vec![(now - 600, 50.0), (now, 30.0)], // falling: no forecast
        );
        let view = usage_view::build(
            &p.accounts,
            &p.history,
            &usage_view::ViewOpts {
                now,
                warn_percent: cfg().warn_percent,
                crit_percent: cfg().crit_percent,
                peak_only: false,
            },
        );
        let rows = &view.accounts[0].rows;
        assert_eq!(rows.len(), 2);
        assert!(trend_row(&p, &rows[0], false).is_some());
        assert!(trend_row(&p, &rows[1], false).is_none());
    }

    #[test]
    fn compact_overlay_hides_account_facts_and_keeps_only_the_peak_window() {
        let rich = AccountUsage::ok(
            "a",
            "A",
            Some("max".into()),
            vec![
                UsageWindow::with_len("weekly", 40.0, None, Some(10_080)),
                UsageWindow::with_len("5h", 92.0, None, Some(300)),
            ],
        )
        .with_home("/home/u/.claude-profiles/work/.claude")
        .with_identity(&thegn_core::usage::ClaudeIdentity {
            org_name: Some("Acme".into()),
            ..Default::default()
        });
        let bare = AccountUsage::ok("b", "B", None, vec![]);
        let p = UsagePayload {
            accounts: vec![rich, bare],
            ..Default::default()
        };
        let secs = sections(&p, None, &cfg());
        let table = secs
            .iter()
            .find_map(|section| match section {
                Section::Table(table) => Some(table),
                _ => None,
            })
            .expect("the peak window table");
        assert_eq!(table.rows.len(), 2);
        assert!(matches!(&table.rows[0][3], Cell::Text(name, _) if name.trim() == "5-hour"));
        assert!(matches!(&table.rows[0][5], Cell::Text(percent, _) if percent.trim() == "92%"));
        assert!(matches!(&table.rows[1][3], Cell::Text(name, _) if name.trim() == "—"));
        assert!(!secs.iter().any(|section| {
            matches!(section, Section::Heading { label, .. } if label.contains("org Acme") || label.contains("work/.claude"))
        }));
        assert!(matches!(&table.rows[1][1], Cell::Text(label, _) if label == "B"));
    }

    #[test]
    fn legend_closes_the_overlay() {
        let p = UsagePayload {
            accounts: vec![AccountUsage::ok("a", "A", None, vec![])],
            ..Default::default()
        };
        let secs = sections(&p, None, &cfg());
        assert!(secs.iter().any(|s| matches!(s, Section::Table(t)
                    if matches!(&t.rows[0][1], Cell::Text(label, _) if label == "A"))));
    }

    #[test]
    fn bar_tones_follow_the_configured_thresholds() {
        // §1.6 regression pin: the same 70% window under two `[usage]`
        // thresholds. It must not be green in the overlay while the panel and
        // the badge (which read the config) show amber.
        let p = UsagePayload {
            accounts: vec![AccountUsage::ok(
                "a",
                "A",
                None,
                vec![UsageWindow::new("5h", 70.0, None)],
            )],
            ..Default::default()
        };
        let bar_tone = |cfg: &UsageConfig| {
            sections(&p, None, cfg)
                .iter()
                .filter_map(|s| match s {
                    Section::Table(t) => t.rows.iter().find_map(|r| match &r[4] {
                        Cell::Bar(_, _, tone) => Some(*tone),
                        _ => None,
                    }),
                    _ => None,
                })
                .next()
                .expect("a bar cell")
        };
        let hot = UsageConfig {
            enabled: true,
            warn_percent: 60.0,
            ..UsageConfig::default()
        };
        assert_eq!(bar_tone(&hot), Tok::Hue(Hue::Amber), "70% at warn 60");
        assert_eq!(
            bar_tone(&UsageConfig {
                enabled: true,
                ..UsageConfig::default()
            }),
            Tok::Hue(Hue::Green),
            "70% at the 75/90 defaults"
        );
    }

    #[test]
    fn overview_uses_one_row_per_account_without_account_spacers() {
        let p = UsagePayload {
            accounts: vec![
                AccountUsage::ok("a", "A", None, vec![UsageWindow::new("5h", 10.0, None)]),
                AccountUsage::ok("b", "B", None, vec![UsageWindow::new("5h", 20.0, None)]),
                AccountUsage::ok("c", "C", None, vec![UsageWindow::new("5h", 30.0, None)]),
            ],
            ..Default::default()
        };
        let secs = sections(&p, None, &cfg());
        let table = secs
            .iter()
            .find_map(|section| match section {
                Section::Table(table) => Some(table),
                _ => None,
            })
            .expect("one overview table");
        assert_eq!(table.rows.len(), 3, "all accounts occupy one row each");
    }

    #[test]
    fn metric_rows_carry_plain_names_pct_and_countdown() {
        let now = thegn_core::util::now();
        let p = UsagePayload {
            accounts: vec![AccountUsage::ok(
                "claude",
                "Claude",
                Some("max".into()),
                vec![UsageWindow::with_len(
                    "5h",
                    40.0,
                    Some(now + 3600),
                    Some(300),
                )],
            )],
            ..Default::default()
        };
        let secs = sections(&p, None, &cfg());
        let Section::Table(t) = secs
            .iter()
            .find(|s| matches!(s, Section::Table(_)))
            .unwrap()
        else {
            panic!("expected the metric table");
        };
        assert_eq!(t.rows.len(), 1);
        // The window's length is the name, not a ghost "/5h" fragment to
        // assemble mentally.
        let Cell::Text(name, _) = &t.rows[0][3] else {
            panic!("expected a name cell");
        };
        assert_eq!(name.trim_end(), "5-hour");
        assert!(matches!(&t.rows[0][4], Cell::Bar(..)));
        let Cell::Text(pct, _) = &t.rows[0][5] else {
            panic!("expected a pct cell");
        };
        assert_eq!(pct.trim(), "40%");
        let Cell::Text(reset, _) = &t.rows[0][6] else {
            panic!("expected a reset cell");
        };
        assert!(reset.starts_with("resets in "), "{reset}");
    }

    #[test]
    fn a_trend_needs_a_forecast_and_two_points_in_the_current_run() {
        let now = thegn_core::util::now();
        let mut p = UsagePayload::default();
        let acct = AccountUsage::ok(
            "acct",
            "Acct",
            None,
            vec![UsageWindow::with_len(
                "5h",
                30.0,
                Some(now + 86_400),
                Some(300),
            )],
        );
        let opts = usage_view::ViewOpts {
            now,
            warn_percent: 75.0,
            crit_percent: 90.0,
            peak_only: false,
        };
        let key = history_key("acct", "5h");

        // No history at all → no row.
        let r = usage_view::build(std::slice::from_ref(&acct), &p.history, &opts).accounts[0].rows
            [0]
        .clone();
        assert!(trend_row(&p, &r, false).is_none());

        // One point is not a trend.
        p.history.insert(key.clone(), vec![(now - 600, 10.0)]);
        let r = usage_view::build(std::slice::from_ref(&acct), &p.history, &opts).accounts[0].rows
            [0]
        .clone();
        assert!(trend_row(&p, &r, false).is_none());

        // Rising samples ten minutes apart: a forecast ⇒ exactly one row, and
        // the spark carries the current run.
        p.history
            .insert(key.clone(), vec![(now - 600, 10.0), (now, 30.0)]);
        let r = usage_view::build(std::slice::from_ref(&acct), &p.history, &opts).accounts[0].rows
            [0]
        .clone();
        let Some(Section::Sparkrow { spark, cur, .. }) = trend_row(&p, &r, false) else {
            panic!("expected a sparkrow");
        };
        assert_eq!(spark, vec![10.0, 30.0]);
        assert!(cur.starts_with("runs out in"), "{cur}");

        // Falling samples: no forecast ⇒ no row, even with enough points —
        // the old decorative-squiggle case.
        p.history
            .insert(key.clone(), vec![(now - 600, 30.0), (now, 10.0)]);
        let r = usage_view::build(std::slice::from_ref(&acct), &p.history, &opts).accounts[0].rows
            [0]
        .clone();
        assert!(
            trend_row(&p, &r, false).is_none(),
            "no forecast, no sparkline"
        );
    }

    #[test]
    fn token_block_says_host_wide_and_admits_truncation() {
        use thegn_core::usage_tokens::{TokenRollup, TranscriptTokens};
        let mut rollup = TokenRollup {
            records: 3,
            total: TranscriptTokens {
                input: 1_000,
                output: 200,
                cache_read: 5_000,
                cache_creation: 300,
                thinking: 10,
            },
            ..Default::default()
        };
        rollup.by_model.insert(
            "claude-opus-4-8".into(),
            TranscriptTokens {
                input: 1_000,
                ..Default::default()
            },
        );
        let secs = token_sections(&TokenRollupView {
            rollup: rollup.clone(),
            skipped: 0,
        });
        let Section::HeadingToned { label, note, .. } = &secs[0] else {
            panic!("expected a heading");
        };
        // The disclaimer is the point: these totals pool several accounts'
        // transcripts and cannot be attributed to any one of them.
        assert!(label.contains("host-wide"), "{label}");
        assert_eq!(note, "3 responses");
        assert!(
            !secs
                .iter()
                .any(|section| matches!(section, Section::Table(_)))
        );

        // A truncated scan must say so rather than present a floor as a total.
        let secs = token_sections(&TokenRollupView {
            rollup: rollup.clone(),
            skipped: 12,
        });
        let Section::HeadingToned { note, .. } = &secs[0] else {
            panic!("expected a heading");
        };
        assert!(note.contains("+12 incomplete files"), "{note}");

        // Nothing counted → no block at all.
        assert!(
            token_sections(&TokenRollupView {
                rollup: TokenRollup::default(),
                skipped: 0
            })
            .is_empty()
        );
    }

    #[test]
    fn hidden_accounts_do_not_drive_the_consent_banner_or_header_counts() {
        // A hidden consent-off Claude account must not resurrect the Claude
        // group as a live-fetch banner, nor count in the reporting header.
        let mut claude = AccountUsage::unavailable("claude", "Hidden", "live fetch off")
            .with_reason(UsageReason::ConsentOff, "live fetch off");
        claude.fetched_at = Some(thegn_core::util::now());
        let codex = AccountUsage::ok(
            "codex",
            "Work",
            None,
            vec![UsageWindow::new("5h", 12.0, None)],
        );
        let cfg = UsageConfig {
            enabled: true,
            hidden: vec!["Hidden".into()],
            // The banner follows this switch, never an account's own state.
            allow_network: true,
            ..UsageConfig::default()
        };
        let secs = sections(
            &UsagePayload {
                accounts: vec![claude, codex],
                ..Default::default()
            },
            None,
            &cfg,
        );
        assert!(
            !secs.iter().any(|s| matches!(
                s,
                Section::Heading { label, .. } if label.starts_with("Live fetch is off.")
            )),
            "hidden account produced the consent banner"
        );
        assert!(
            !secs
                .iter()
                .any(|s| matches!(s, Section::HeadingToned { label, .. } if label == "CLAUDE")),
            "hidden account produced a Claude group"
        );
        let Section::Heading {
            note: Some(note), ..
        } = &secs[0]
        else {
            panic!("expected the summary heading");
        };
        assert!(note.starts_with("1 of 1 reporting"), "{note}");
        assert!(note.contains("waiting for first fetch"), "{note}");
    }
}
