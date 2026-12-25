//! The usage topic's conversions: every field survives a round trip, and a
//! body written by a different build degrades instead of failing.

use super::*;

fn account(state: UsageState) -> AccountUsage {
    AccountUsage {
        provider: "claude".into(),
        account_label: "work".into(),
        plan: Some("max".into()),
        windows: vec![
            UsageWindow::with_len("5h", 41.5, Some(1_800_000_000), Some(300)),
            UsageWindow::new("weekly", 12.0, None),
        ],
        state,
        fetched_at: Some(1_799_999_000),
        observed_at: Some(1_799_999_500),
        stale: true,
        note: Some("a note".into()),
        reason: UsageReason::RateLimited {
            retry_after: Some("30s".into()),
        },
        key: "acct-1".into(),
        email: Some("a@example.test".into()),
        org: Some("Org".into()),
        seat_tier: Some("team_standard".into()),
        rate_limit_tier: Some("default_claude_max_20x".into()),
        home: Some(PathBuf::from("/home/u/.claude")),
        tokens: Some(TokenTotals {
            input: 1,
            cached_input: 2,
            output: 3,
            reasoning_output: 4,
            total: 10,
        }),
    }
}

fn tokens(n: u64) -> TranscriptTokens {
    TranscriptTokens {
        input: n,
        output: n + 1,
        cache_read: n + 2,
        cache_creation: n + 3,
        thinking: n + 4,
    }
}

fn agg(n: u64) -> Agg {
    Agg {
        requests: n,
        ok: n - 1,
        failed: 1,
        input_tokens: n * 10,
        output_tokens: n * 20,
        cache_read_tokens: n * 30,
        cache_creation_tokens: n * 40,
        cost_usd: n as f64 * 0.25,
        duration_p50_ms: 100,
        duration_p95_ms: 900,
        avg_ttfb_ms: 50,
        tokens_per_sec: 33.5,
        last_tokens_per_sec: Some(40.0),
    }
}

fn full() -> UsageSnapshot {
    UsageSnapshot {
        accounts: vec![
            account(UsageState::Ok),
            account(UsageState::Loading),
            account(UsageState::Unavailable),
        ],
        history: [
            ("acct-1#5h".to_owned(), vec![(100, 10.0), (200, 20.5)]),
            ("acct-1#weekly".to_owned(), Vec::new()),
        ]
        .into(),
        tokens: Some((
            TokenRollup {
                by_day: [("2026-01-02".to_owned(), tokens(1))].into(),
                by_model: [("opus".to_owned(), tokens(2))].into(),
                by_project: [("thegn".to_owned(), tokens(3))].into(),
                total: tokens(4),
                records: 12,
            },
            3,
        )),
        proxy_spend: Some(Rollup {
            totals: agg(5),
            by_backend: vec![NamedAgg {
                name: "anthropic".into(),
                agg: agg(3),
            }],
            by_route: vec![NamedAgg {
                name: "chat".into(),
                agg: agg(2),
            }],
            by_scope: vec![NamedAgg {
                name: "global".into(),
                agg: agg(4),
            }],
        }),
        gathered_at: 1_800_000_123,
    }
}

#[test]
fn every_field_survives_the_wire() {
    let snapshot = full();
    assert_eq!(from_view(&to_view(&snapshot)), snapshot);
}

#[test]
fn every_field_survives_the_json_a_client_receives() {
    let snapshot = full();
    let json = serde_json::to_string(&to_view(&snapshot)).expect("serializes");
    let view: UsageView = serde_json::from_str(&json).expect("deserializes");
    assert_eq!(from_view(&view), snapshot);
}

#[test]
fn an_empty_snapshot_is_the_default_body() {
    let empty = UsageSnapshot::default();
    assert_eq!(to_view(&empty), UsageView::default());
    assert_eq!(from_view(&UsageView::default()), empty);
}

#[test]
fn absent_optional_parts_stay_absent() {
    let mut snapshot = full();
    snapshot.tokens = None;
    snapshot.proxy_spend = None;
    snapshot.accounts[0].home = None;
    snapshot.accounts[0].tokens = None;
    let back = from_view(&to_view(&snapshot));
    assert_eq!(back, snapshot);
    assert!(back.tokens.is_none() && back.proxy_spend.is_none());
}

#[test]
fn a_state_a_newer_service_invented_reads_as_unavailable() {
    let view: UsageView =
        serde_json::from_str(r#"{"accounts":[{"provider":"x","state":"throttled"}]}"#)
            .expect("tolerant decode");
    let snapshot = from_view(&view);
    assert_eq!(snapshot.accounts[0].state, UsageState::Unavailable);
}

#[test]
fn older_wire_windows_fall_back_to_legacy_label_classification() {
    let view: UsageView = serde_json::from_str(
        r#"{"accounts":[{"provider":"claude","windows":[
          {"label":"weekly","used_percent":40},
          {"label":"weekly Fable","used_percent":100}
        ]}]}"#,
    )
    .expect("older view without scope deserializes");
    let snapshot = from_view(&view);
    assert_eq!(
        snapshot.accounts[0].windows[0].scope(),
        UsageWindowScope::General
    );
    assert_eq!(
        snapshot.accounts[0].windows[1].scope(),
        UsageWindowScope::ModelScoped
    );
}

#[cfg(unix)]
#[test]
fn a_home_path_that_is_not_utf8_is_carried_lossily_not_dropped() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;
    let mut snapshot = full();
    snapshot.accounts.truncate(1);
    snapshot.accounts[0].home = Some(PathBuf::from(OsString::from_vec(
        b"/home/\xff/.claude".to_vec(),
    )));
    let back = from_view(&to_view(&snapshot));
    let home = back.accounts[0].home.as_ref().expect("the home survives");
    assert!(home.to_string_lossy().starts_with("/home/"));
}

#[test]
fn counters_larger_than_this_platform_reads_saturate() {
    let view = UsageView {
        tokens: Some(UsageTokensView {
            records: u64::MAX,
            skipped: 2,
            ..Default::default()
        }),
        ..Default::default()
    };
    let (rollup, skipped) = from_view(&view).tokens.expect("tokens");
    assert_eq!(rollup.records, usize::MAX);
    assert_eq!(skipped, 2);
}

#[test]
fn a_scope_a_newer_service_invented_reads_like_an_absent_one() {
    let json = r#"{"label":"weekly","used_percent":1.0,"scope":"team_scoped"}"#;
    let mut view: UsageWindowView = serde_json::from_str(json).expect("the window still decodes");
    assert_eq!(view.scope, Some(UsageWindowScopeView::Unknown));
    let unknown = window_back(&view);
    view.scope = None;
    assert_eq!(unknown, window_back(&view));
}
