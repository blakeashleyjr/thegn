//! The `usage` view topic's wire conversion: [`UsageSnapshot`] (what the host's
//! widgets hold) to and from [`crate::view::UsageView`] (what the service
//! publishes).
//!
//! The wire types live in `thegn-proto` so a browser or native client can read
//! them without this crate; the domain types ([`AccountUsage`], [`TokenRollup`],
//! the proxy [`Rollup`]) stay here because the renderers, the alert state
//! machine and the layout model are written against them. Both directions are
//! written field for field with no `..Default::default()`, so a field added to
//! either side is a compile error here rather than a silent omission on the
//! wire.
//!
//! Pure: no I/O, no clock. A value this build cannot represent (an account
//! state a newer service invented) degrades to the closest known one instead of
//! failing the whole body.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::proxy::stats::{Agg, NamedAgg, Rollup};
use crate::usage::{
    AccountUsage, TokenTotals, UsageReason, UsageState, UsageWindow, UsageWindowScope,
};
use crate::usage_tokens::{TokenRollup, TranscriptTokens};
use crate::view::{
    ProxyAggView, ProxyNamedAggView, ProxySpendView, TranscriptTokensView, UsageAccountView,
    UsageReasonView, UsageSamplePoint, UsageStateView, UsageTokenTotalsView, UsageTokensView,
    UsageView, UsageWindowScopeView, UsageWindowView,
};

/// Recent samples per window, oldest first, keyed `<account key>#<label>`.
pub type UsageHistory = BTreeMap<String, Vec<(i64, f32)>>;

/// Everything the `usage` topic carries, in the domain types.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageSnapshot {
    pub accounts: Vec<AccountUsage>,
    pub history: UsageHistory,
    /// The transcript rollup and the count of files its scan left out.
    pub tokens: Option<(TokenRollup, usize)>,
    pub proxy_spend: Option<Rollup>,
    /// Unix seconds the accounts were gathered at.
    pub gathered_at: i64,
}

fn window(w: &UsageWindow) -> UsageWindowView {
    UsageWindowView {
        label: w.label.clone(),
        used_percent: w.used_percent,
        resets_at: w.resets_at,
        window_minutes: w.window_minutes,
        scope: Some(match w.scope {
            UsageWindowScope::General => UsageWindowScopeView::General,
            UsageWindowScope::ModelScoped => UsageWindowScopeView::ModelScoped,
        }),
    }
}

fn reason(r: &UsageReason) -> UsageReasonView {
    match r {
        UsageReason::ConsentOff => UsageReasonView::ConsentOff,
        UsageReason::SignedOut => UsageReasonView::SignedOut,
        UsageReason::SessionExpired => UsageReasonView::SessionExpired,
        UsageReason::RateLimited { retry_after } => UsageReasonView::RateLimited {
            retry_after: retry_after.clone(),
        },
        UsageReason::Unreachable => UsageReasonView::Unreachable,
        UsageReason::Http(status) => UsageReasonView::Http { status: *status },
        UsageReason::NotInstalled => UsageReasonView::NotInstalled,
        UsageReason::NoSessions => UsageReasonView::NoSessions,
        UsageReason::Other(message) => UsageReasonView::Other {
            message: message.clone(),
        },
    }
}

fn reason_back(r: &UsageReasonView) -> UsageReason {
    match r {
        UsageReasonView::ConsentOff => UsageReason::ConsentOff,
        UsageReasonView::SignedOut => UsageReason::SignedOut,
        UsageReasonView::SessionExpired => UsageReason::SessionExpired,
        UsageReasonView::RateLimited { retry_after } => UsageReason::RateLimited {
            retry_after: retry_after.clone(),
        },
        UsageReasonView::Unreachable => UsageReason::Unreachable,
        UsageReasonView::Http { status } => UsageReason::Http(*status),
        UsageReasonView::NotInstalled => UsageReason::NotInstalled,
        UsageReasonView::NoSessions => UsageReason::NoSessions,
        UsageReasonView::Other { message } => UsageReason::Other(message.clone()),
        // An older daemon sent no reason: main's default for a row.
        UsageReasonView::None => UsageReason::Other(String::new()),
    }
}

fn account(a: &AccountUsage) -> UsageAccountView {
    UsageAccountView {
        provider: a.provider.clone(),
        account_label: a.account_label.clone(),
        plan: a.plan.clone(),
        windows: a.windows.iter().map(window).collect(),
        state: match a.state {
            UsageState::Ok => UsageStateView::Ok,
            UsageState::Loading => UsageStateView::Loading,
            UsageState::Unavailable => UsageStateView::Unavailable,
        },
        fetched_at: a.fetched_at,
        observed_at: a.observed_at,
        stale: a.stale,
        note: a.note.clone(),
        reason: reason(&a.reason),
        key: a.key.clone(),
        email: a.email.clone(),
        org: a.org.clone(),
        seat_tier: a.seat_tier.clone(),
        rate_limit_tier: a.rate_limit_tier.clone(),
        home: a
            .home
            .as_ref()
            .map(|home| home.to_string_lossy().into_owned()),
        tokens: a.tokens.map(|t| UsageTokenTotalsView {
            input: t.input,
            cached_input: t.cached_input,
            output: t.output,
            reasoning_output: t.reasoning_output,
            total: t.total,
        }),
    }
}

fn transcript(t: &TranscriptTokens) -> TranscriptTokensView {
    TranscriptTokensView {
        input: t.input,
        output: t.output,
        cache_read: t.cache_read,
        cache_creation: t.cache_creation,
        thinking: t.thinking,
    }
}

fn buckets(map: &BTreeMap<String, TranscriptTokens>) -> BTreeMap<String, TranscriptTokensView> {
    map.iter()
        .map(|(k, v)| (k.clone(), transcript(v)))
        .collect()
}

fn agg(a: &Agg) -> ProxyAggView {
    ProxyAggView {
        requests: a.requests,
        ok: a.ok,
        failed: a.failed,
        input_tokens: a.input_tokens,
        output_tokens: a.output_tokens,
        cache_read_tokens: a.cache_read_tokens,
        cache_creation_tokens: a.cache_creation_tokens,
        cost_usd: a.cost_usd,
        duration_p50_ms: a.duration_p50_ms,
        duration_p95_ms: a.duration_p95_ms,
        avg_ttfb_ms: a.avg_ttfb_ms,
        tokens_per_sec: a.tokens_per_sec,
        last_tokens_per_sec: a.last_tokens_per_sec,
    }
}

fn named(rows: &[NamedAgg]) -> Vec<ProxyNamedAggView> {
    rows.iter()
        .map(|row| ProxyNamedAggView {
            name: row.name.clone(),
            agg: agg(&row.agg),
        })
        .collect()
}

/// The wire body for `snapshot`.
pub fn to_view(snapshot: &UsageSnapshot) -> UsageView {
    UsageView {
        accounts: snapshot.accounts.iter().map(account).collect(),
        history: snapshot
            .history
            .iter()
            .map(|(key, points)| {
                (
                    key.clone(),
                    points
                        .iter()
                        .map(|&(at, used_percent)| UsageSamplePoint { at, used_percent })
                        .collect(),
                )
            })
            .collect(),
        tokens: snapshot
            .tokens
            .as_ref()
            .map(|(rollup, skipped)| UsageTokensView {
                by_day: buckets(&rollup.by_day),
                by_model: buckets(&rollup.by_model),
                by_project: buckets(&rollup.by_project),
                total: transcript(&rollup.total),
                records: rollup.records as u64,
                skipped: *skipped as u64,
            }),
        proxy_spend: snapshot.proxy_spend.as_ref().map(|rollup| ProxySpendView {
            totals: agg(&rollup.totals),
            by_backend: named(&rollup.by_backend),
            by_route: named(&rollup.by_route),
            by_scope: named(&rollup.by_scope),
        }),
        gathered_at: snapshot.gathered_at,
        truncated: false,
    }
}

fn window_back(w: &UsageWindowView) -> UsageWindow {
    let mut window = UsageWindow::with_len(&w.label, w.used_percent, w.resets_at, w.window_minutes);
    match w.scope {
        Some(UsageWindowScopeView::General) => {
            window = window.with_scope(UsageWindowScope::General);
        }
        Some(UsageWindowScopeView::ModelScoped) => {
            window = window.with_scope(UsageWindowScope::ModelScoped);
        }
        // Keep the scope read from the label.
        Some(UsageWindowScopeView::Unknown) | None => {}
    }
    window
}

fn account_back(a: &UsageAccountView) -> AccountUsage {
    AccountUsage {
        provider: a.provider.clone(),
        account_label: a.account_label.clone(),
        plan: a.plan.clone(),
        windows: a.windows.iter().map(window_back).collect(),
        state: match a.state {
            UsageStateView::Ok => UsageState::Ok,
            UsageStateView::Loading => UsageState::Loading,
            UsageStateView::Unavailable => UsageState::Unavailable,
        },
        fetched_at: a.fetched_at,
        observed_at: a.observed_at,
        stale: a.stale,
        note: a.note.clone(),
        reason: reason_back(&a.reason),
        key: a.key.clone(),
        email: a.email.clone(),
        org: a.org.clone(),
        seat_tier: a.seat_tier.clone(),
        rate_limit_tier: a.rate_limit_tier.clone(),
        home: a.home.as_ref().map(PathBuf::from),
        tokens: a.tokens.map(|t| TokenTotals {
            input: t.input,
            cached_input: t.cached_input,
            output: t.output,
            reasoning_output: t.reasoning_output,
            total: t.total,
        }),
    }
}

fn transcript_back(t: &TranscriptTokensView) -> TranscriptTokens {
    TranscriptTokens {
        input: t.input,
        output: t.output,
        cache_read: t.cache_read,
        cache_creation: t.cache_creation,
        thinking: t.thinking,
    }
}

fn buckets_back(
    map: &BTreeMap<String, TranscriptTokensView>,
) -> BTreeMap<String, TranscriptTokens> {
    map.iter()
        .map(|(k, v)| (k.clone(), transcript_back(v)))
        .collect()
}

fn agg_back(a: &ProxyAggView) -> Agg {
    Agg {
        requests: a.requests,
        ok: a.ok,
        failed: a.failed,
        input_tokens: a.input_tokens,
        output_tokens: a.output_tokens,
        cache_read_tokens: a.cache_read_tokens,
        cache_creation_tokens: a.cache_creation_tokens,
        cost_usd: a.cost_usd,
        duration_p50_ms: a.duration_p50_ms,
        duration_p95_ms: a.duration_p95_ms,
        avg_ttfb_ms: a.avg_ttfb_ms,
        tokens_per_sec: a.tokens_per_sec,
        last_tokens_per_sec: a.last_tokens_per_sec,
    }
}

fn named_back(rows: &[ProxyNamedAggView]) -> Vec<NamedAgg> {
    rows.iter()
        .map(|row| NamedAgg {
            name: row.name.clone(),
            agg: agg_back(&row.agg),
        })
        .collect()
}

/// The domain snapshot for a wire body. The inverse of [`to_view`].
pub fn from_view(view: &UsageView) -> UsageSnapshot {
    UsageSnapshot {
        accounts: view.accounts.iter().map(account_back).collect(),
        history: view
            .history
            .iter()
            .map(|(key, points)| {
                (
                    key.clone(),
                    points.iter().map(|p| (p.at, p.used_percent)).collect(),
                )
            })
            .collect(),
        tokens: view.tokens.as_ref().map(|tokens| {
            (
                TokenRollup {
                    by_day: buckets_back(&tokens.by_day),
                    by_model: buckets_back(&tokens.by_model),
                    by_project: buckets_back(&tokens.by_project),
                    total: transcript_back(&tokens.total),
                    records: usize::try_from(tokens.records).unwrap_or(usize::MAX),
                },
                usize::try_from(tokens.skipped).unwrap_or(usize::MAX),
            )
        }),
        proxy_spend: view.proxy_spend.as_ref().map(|spend| Rollup {
            totals: agg_back(&spend.totals),
            by_backend: named_back(&spend.by_backend),
            by_route: named_back(&spend.by_route),
            by_scope: named_back(&spend.by_scope),
        }),
        gathered_at: view.gathered_at,
    }
}

#[cfg(test)]
#[path = "usage_wire_tests.rs"]
mod tests;
