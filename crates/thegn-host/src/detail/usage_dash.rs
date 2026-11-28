//! The AI-account usage overlay (V 300): per-account rate-limit windows
//! (session / weekly / …) rendered as usage bars with a `used %` and a "resets
//! in …" countdown — the TUI take on orca's account-usage view. A child module
//! of `detail` (like `ci_drill`) so it reaches the private `DetailOverlay`
//! fields.
//!
//! Opened by `Action::OpenUsage`: the loop paints a loading shell instantly,
//! `crate::actions::spawn_usage` gathers each harness's local state off-loop
//! (`thegn_svc::usage::gather`), and [`apply_usage`] fills the live overlay when
//! the payload lands on the refresh channel — file reads / live fetches never
//! touch the loop.

use super::{
    Cell, DetailContent, DetailOverlay, Placement, RowActs, Section, SectionsDetail, TableSection,
    spacer,
};
use crate::chrome::S;
use crate::seg::Tok;
use thegn_core::config::UsageConfig;
use thegn_core::theme::Hue;
use thegn_core::usage::{AccountUsage, UsageReason, UsageTone};
use thegn_core::usage_view::{self, MetricRow};

/// The overlay title — also the marker [`apply_usage`] uses to recognise a
/// still-open usage overlay when its async payload lands.
const TITLE: &str = "Usage";

/// Bar width (cells) for each window's usage gauge.
const BAR_W: usize = 24;

/// The off-loop-gathered usage data, carried (boxed) over the loop's refresh
/// channel.
#[derive(Debug, Clone, Default)]
///
/// Carries no token rollup: that arrives on its own `RefreshKind`, because the
/// scan behind it is far slower than a gather and must never delay one.
pub struct UsagePayload {
    /// One entry per tracked account, in display order.
    pub accounts: Vec<AccountUsage>,
    /// Recent history per window, keyed `<account key>#<window label>`, oldest
    /// first — the sparkline and the exhaustion forecast. Read back off-loop
    /// after the samples are written, so the loop never touches the DB.
    pub history: std::collections::BTreeMap<String, Vec<(i64, f32)>>,
    /// Model-proxy spend rollup, computed off-loop from the audit tables during
    /// the same poll (only when `[model_proxy]` is enabled). `None` otherwise.
    pub proxy_spend: Option<thegn_core::proxy::stats::Rollup>,
}

/// A rollup plus what the scan had to leave out. The skip count travels with the
/// numbers so the UI can say the total is a floor — a truncated scan presented
/// as complete is worse than no scan.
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
    };
    ov.rows = ov.content_rows().clamp(1, rows.saturating_sub(3).max(1).min(30));
    ov
}

/// The instant loading shell, opened only when there is nothing cached yet.
pub fn usage_loading(cols: usize, rows: usize) -> DetailOverlay {
    shell(DetailContent::Sections(SectionsDetail {
        cursor: None,
        sections: vec![Section::Heading {
            label: "⠋ gathering usage\u{2026}".into(),
            note: None,
        }],
    }), cols.saturating_sub(4).min(BOX_COLS), rows)
}

/// The overlay rendered straight from cached model state — a warm open shows
/// real numbers on the first frame and refreshes underneath, rather than a
/// "gathering…" placeholder for data the loop already has.
///
/// `cfg` carries the **configured** `[usage] warn_percent` / `crit_percent` —
/// the same thresholds the panel section and the statusbar badge tone against,
/// so a window cannot be amber in one surface and green in another.
pub fn usage_overlay(
    accounts: &[AccountUsage],
    history: &std::collections::BTreeMap<String, Vec<(i64, f32)>>,
    tokens: Option<&TokenRollupView>,
    cfg: &UsageConfig,
    cols: usize,
    rows: usize,
) -> DetailOverlay {
    shell(DetailContent::Sections(SectionsDetail {
        cursor: None,
        sections: usage_sections(
            &UsagePayload {
                accounts: accounts.to_vec(),
                history: history.clone(),
                // Transport-only on this path: the spend rollup reaches the UI
                // as `model.model_proxy_spend` (the panel's usage section), and
                // `usage_sections` never reads it, so the re-render carries none.
                proxy_spend: None,
            },
            tokens,
            cfg,
        ).0,
    }), cols.saturating_sub(4).min(BOX_COLS), rows)
}

/// Re-render the live usage overlay from current state, iff the user still has
/// it open. Returns `true` when it did (repaint).
///
/// Called from both producers — the per-account gather and the token rollup —
/// so whichever lands second does not drop what the first delivered.
pub fn apply_usage(
    slot: &mut Option<DetailOverlay>,
    accounts: &[AccountUsage],
    history: &std::collections::BTreeMap<String, Vec<(i64, f32)>>,
    tokens: Option<&TokenRollupView>,
    cfg: &UsageConfig,
    cols: usize,
    rows: usize,
) -> bool {
    if let Some(ov) = slot.as_mut()
        && ov.title == TITLE
    {
        let refreshed = usage_overlay(accounts, history, tokens, cfg, cols, rows);
        ov.content = refreshed.content;
        ov.rows = refreshed.rows;
        ov.scroll = 0;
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
        n => format!("{} responses (+{n} files not read)", r.records),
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
    let top = r.top_models(4);
    if !top.is_empty() {
        secs.push(Section::Table(TableSection {
            header: Vec::new(),
            rows: top
                .iter()
                .map(|(model, t)| {
                    vec![
                        Cell::Text(model.clone(), Tok::Slot(S::Dim)),
                        Cell::Text(fmt_tokens(t.total()), Tok::Slot(S::Text)),
                    ]
                })
                .collect(),
            sel: None,
        }));
    }
    secs
}

/// Render provider groups in configured order, with actionable account rows.
fn usage_sections(
    p: &UsagePayload,
    tokens: Option<&TokenRollupView>,
    cfg: &UsageConfig,
) -> (Vec<Section>, Vec<RowActs>) {
    if !cfg.enabled {
        return (vec![Section::Heading {
            label: "Usage is off ([usage] enabled)".into(),
            note: None,
        }], Vec::new());
    }
    if p.accounts.is_empty() {
        return (vec![Section::Heading {
            label: if cfg.enabled { format!("No AI accounts found. Searched: {}", cfg.profile_roots.join(", ")) }
                else { "Usage is off ([usage] enabled)".into() },
            note: None,
        }], Vec::new());
    }
    let now = thegn_core::util::now();
    // Toned against the **caller's** configured thresholds, never the module
    // defaults — the panel and the badge read the same config.
    let view = usage_view::build(
        &p.accounts,
        &p.history,
        &usage_view::ViewOpts {
            now,
            warn_percent: cfg.warn_percent,
            crit_percent: cfg.crit_percent,
            // The overlay is the deep surface: every window, not the peak only.
            peak_only: false,
        },
    );
    let updated = p.accounts.iter().filter_map(|a| a.fetched_at).max()
        .map(|at| format!("updated {} ago", thegn_core::usage::fmt_age_ago(at, now)))
        .unwrap_or_else(|| "waiting for first fetch".into());
    let reporting = p.accounts.iter().filter(|a| a.state == thegn_core::usage::UsageState::Ok).count();
    let mut secs = vec![Section::Heading {
        label: "Usage".into(),
        note: Some(format!("{reporting} of {} reporting · {updated}", p.accounts.len())),
    }];
    let mut providers: Vec<String> = cfg.providers.clone();
    for a in &view.accounts {
        if !providers.iter().any(|provider| provider == &a.key) {
            let provider = p.accounts.iter().find(|raw| raw.key == a.key).map(|raw| raw.provider.clone()).unwrap_or_default();
            if !providers.contains(&provider) { providers.push(provider); }
        }
    }
    let mut first = true;
    for provider in providers {
        let claude_accounts: Vec<_> = p.accounts.iter().filter(|a| a.provider == "claude").collect();
        let all_claude_consent_off = provider == "claude"
            && !claude_accounts.is_empty()
            && claude_accounts.iter().all(|a| a.reason == UsageReason::ConsentOff);
        if all_claude_consent_off {
            if !first { secs.push(spacer()); }
            first = false;
            secs.push(Section::HeadingToned {
                label: "CLAUDE".into(), label_tone: Tok::Slot(S::Dim),
                note: String::new(), tone: Tok::Slot(S::Dim),
            });
            secs.push(Section::Heading {
                label: "Live fetch is off. Claude keeps no usage on disk. Press n to allow (sends your saved token to api.anthropic.com)".into(),
                note: None,
            });
            continue;
        }
        let mut members: Vec<_> = view.accounts.iter().filter(|a| {
            p.accounts.iter().find(|raw| raw.key == a.key).is_some_and(|raw| raw.provider == provider)
        }).collect();
        if members.is_empty() { continue; }
        members.sort_by(|a, b| {
            let rank = |account: &&usage_view::AccountView| match (account.state, account.stale) {
                (thegn_core::usage::UsageState::Ok, false) => 0,
                (thegn_core::usage::UsageState::Ok, true) => 1,
                (_, true) => 2,
                _ => 3,
            };
            rank(a).cmp(&rank(b)).then_with(|| {
                b.peak_percent.unwrap_or(-1.0).total_cmp(&a.peak_percent.unwrap_or(-1.0))
            })
        });
        if !first { secs.push(spacer()); }
        first = false;
        secs.push(Section::HeadingToned {
            label: provider.to_uppercase(), label_tone: Tok::Slot(S::Text),
            note: format!("{} account{}", members.len(), if members.len() == 1 { "" } else { "s" }),
            tone: Tok::Slot(S::Dim),
        });
        for a in members {
        // A blank BETWEEN accounts — never before the first, never after the
        // last. Without it the blocks run together and nothing is greppable.
        // The account's peak tone on both the label (bold) and the note, so
        // the leading — worst — account is the loudest thing on screen.
        // `None` (loading / unavailable / bare) stays dim.
        let tone = if a.stale {
            Tok::Slot(S::Dim)
        } else {
            a.tone.map(tone_tok).unwrap_or(Tok::Slot(S::Dim))
        };
        let note = if a.stale {
            let age = a
                .fetched_at
                .map(|at| thegn_core::usage::fmt_age_ago(at, now))
                .unwrap_or_else(|| "unknown".into());
            format!("{} · as of {age} ago", a.note)
        } else {
            a.note.clone()
        };
        let raw = p.accounts.iter().find(|raw| raw.key == a.key);
        let label = raw.and_then(|raw| raw.email.as_deref()).unwrap_or(&a.label).to_string();
        secs.push(Section::HeadingToned {
            label: format!("› {label}"),
            label_tone: tone,
            note,
            tone,
        });
        if !a.rows.is_empty() {
            // One table per account, but every name arrives pre-padded to the
            // view's shared `name_w` — so the bar and % columns line up down
            // the whole overlay without touching the drawing code.
            secs.push(Section::Table(TableSection {
                header: Vec::new(),
                rows: a.rows.iter().map(|r| metric_cells(r, a.stale)).collect(),
                sel: None,
            }));
            for r in &a.rows {
                if let Some(row) = trend_row(p, r, a.stale) {
                    secs.push(row);
                }
            }
        }
        // The identity facts close the block, below the numbers: what tells
        // two same-plan accounts apart, not what the reader opened the overlay
        // for. One dim row, gone entirely when nothing is known.
        if !a.facts.is_empty() {
            secs.push(Section::Heading {
                label: a.facts.clone(),
                note: None,
            });
        }
        }
    }
    if let Some(v) = tokens {
        secs.extend(token_sections(v));
    }
    (secs, Vec::new())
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
        Cell::Text(r.name.trim_end_matches(" window").to_string(), Tok::Slot(S::Dim)),
        Cell::Bar(
            r.frac,
            BAR_W,
            if stale { Tok::Slot(S::Dim) } else { tone_tok(r.tone) },
        ),
        Cell::Text(r.pct.clone(), value_tone),
        Cell::Text(r.resets.clone(), Tok::Slot(S::Dim)),
        Cell::Text(r.forecast.clone(), Tok::Slot(S::Ghost)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> UsageConfig { UsageConfig::default() }

    #[test]
    fn empty_and_disabled_states_are_explicit() {
        let (empty, _) = usage_sections(&UsagePayload::default(), None, &cfg());
        assert!(matches!(&empty[0], Section::Heading { label, .. } if label.starts_with("No AI accounts found")));
        let mut disabled = cfg();
        disabled.enabled = false;
        let (off, _) = usage_sections(&UsagePayload::default(), None, &disabled);
        assert!(matches!(&off[0], Section::Heading { label, .. } if label == "Usage is off ([usage] enabled)"));
    }

    #[test]
    fn claude_consent_off_collapses_to_one_banner() {
        let account = AccountUsage::unavailable("claude", "work", "live fetch off")
            .with_reason(UsageReason::ConsentOff, "live fetch off");
        let (sections, _) = usage_sections(&UsagePayload { accounts: vec![account], ..Default::default() }, None, &cfg());
        assert_eq!(sections.iter().filter(|s| matches!(s, Section::Heading { label, .. } if label.starts_with("Live fetch is off."))).count(), 1);
        assert_eq!(sections.iter().filter(|s| matches!(s, Section::HeadingToned { label, .. } if label == "› work")).count(), 0);
    }

    #[test]
    fn windows_use_full_bar_width_and_account_data() {
        let account = AccountUsage::ok("codex", "blake", Some("Pro".into()), vec![
            thegn_core::usage::UsageWindow::with_len("weekly", 31.0, None, Some(10_080)),
        ]);
        let (sections, _) = usage_sections(&UsagePayload { accounts: vec![account], ..Default::default() }, None, &cfg());
        let table = sections.iter().find_map(|s| match s { Section::Table(t) => Some(t), _ => None }).expect("window table");
        assert!(matches!(table.rows[0][1], Cell::Bar(_, 24, _)));
        assert!(sections.iter().any(|s| matches!(s, Section::HeadingToned { label, .. } if label == "› blake")));
    }

    #[test]
    fn provider_accounts_sort_reporting_peak_then_stale_then_failure() {
        use thegn_core::usage::UsageWindow;

        let accounts = vec![
            AccountUsage::unavailable("claude", "failed", "signed out"),
            AccountUsage::ok("claude", "healthy low", None, vec![UsageWindow::new("5h", 20.0, None)]),
            AccountUsage::ok("claude", "healthy high", None, vec![UsageWindow::new("5h", 80.0, None)]),
            {
                let mut a = AccountUsage::unavailable("claude", "stale", "fetch failed");
                a.windows = vec![UsageWindow::new("5h", 99.0, None)];
                a.stale = true;
                a
            },
        ];
        let (sections, _) = usage_sections(&UsagePayload { accounts, ..Default::default() }, None, &cfg());
        let names: Vec<_> = sections.iter().filter_map(|s| match s {
            Section::HeadingToned { label, .. } if label.starts_with("› ") => Some(label.as_str()),
            _ => None,
        }).collect();
        assert_eq!(names, ["› healthy high", "› healthy low", "› stale", "› failed"]);
    }

    #[test]
    fn requested_width_tracks_terminal_width() {
        assert_eq!(usage_loading(120, 30).cols, 116);
        assert_eq!(usage_loading(64, 30).cols, 60);
    }
}
