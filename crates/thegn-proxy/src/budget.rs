//! Per-agent identity, spend attribution, and budget enforcement (group V).
//!
//! A request authenticates with a virtual attribution key ([`thegn_core::proxy::
//! attribution`]) that is host-signed: the caller-scope chain is baked in at
//! mint time, so the proxy resolves the caller with no DB lookup. Spend is
//! attributed to that scope plus every enclosing scope up to `global`, and a
//! pre-routing check refuses (or downgrades) when a configured cap or the manual
//! kill-switch is hit. Budget *ceilings* come from `[model_proxy.budget]`; the
//! `model_proxy_budget_state` table holds only the rolling accumulators.

use std::sync::OnceLock;
use thegn_core::proxy::attribution;
use thegn_core::store::ModelProxyStore;
use thegn_core::{budget_alert::cap_breaches, budget_alert::window_lapsed};

use crate::model::BudgetSettings;
use crate::shared::SharedDb;

/// The resolved caller behind a request.
#[derive(Clone, Debug, Default)]
pub struct Identity {
    /// Budget scope, e.g. `global`, `agent:<name>`, `worktree:<path>`,
    /// `workspace:<repo_path>`.
    pub scope: String,
    /// Agent budget dimension bound into the signed key.
    pub agent_scope: Option<String>,
    /// The enclosing workspace scope (`workspace:<repo_path>`).
    pub workspace: Option<String>,
    /// The worktree's zone scope (`zone:<name>`), when it belongs to one.
    pub zone: Option<String>,
    /// The virtual key's upstream-account binding: routing prefers this
    /// provider's lanes so a workspace's traffic sticks to its scoped account.
    pub upstream: Option<String>,
    /// Authentication failure; checked before any budget lookup.
    pub rejected: Option<String>,
}

static ATTRIBUTION_SECRET: OnceLock<Vec<u8>> = OnceLock::new();

#[cfg(test)]
pub(crate) const TEST_ATTRIBUTION_SECRET: &[u8] = b"budget-test-secret";

#[cfg(test)]
pub(crate) fn install_test_attribution_secret() {
    assert_eq!(
        ATTRIBUTION_SECRET
            .get_or_init(|| TEST_ATTRIBUTION_SECRET.to_vec())
            .as_slice(),
        TEST_ATTRIBUTION_SECRET
    );
}

/// Installs the host-provided signing secret once per daemon process.
pub fn install_attribution_secret(secret: Vec<u8>) -> Result<(), Vec<u8>> {
    ATTRIBUTION_SECRET.set(secret)
}

impl Identity {
    /// The anonymous/global identity used when no virtual key is presented.
    pub fn global() -> Self {
        Self {
            scope: "global".to_string(),
            ..Self::default()
        }
    }

    /// The `agent` label derived from an `agent:<name>` scope, for audit rows.
    pub fn agent(&self) -> Option<String> {
        self.agent_scope
            .as_deref()
            .and_then(|s| s.strip_prefix("agent:").map(str::to_string))
            .or_else(|| self.scope.strip_prefix("agent:").map(str::to_string))
    }

    /// The `worktree` label derived from a `worktree:<path>` scope.
    pub fn worktree(&self) -> Option<String> {
        self.scope.strip_prefix("worktree:").map(str::to_string)
    }

    /// The workspace label (repo path) for audit rows.
    pub fn workspace_label(&self) -> Option<String> {
        self.scope
            .strip_prefix("workspace:")
            .map(str::to_string)
            .or_else(|| {
                self.workspace
                    .as_deref()
                    .and_then(|w| w.strip_prefix("workspace:"))
                    .map(str::to_string)
            })
    }

    /// The budget scopes this identity's spend rolls into, most specific first,
    /// deduped: scope → agent → workspace → zone → global.
    pub fn budget_scopes(&self) -> Vec<&str> {
        let mut out: Vec<&str> = vec![self.scope.as_str()];
        for s in [
            self.agent_scope.as_deref(),
            self.workspace.as_deref(),
            self.zone.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !out.contains(&s) {
                out.push(s);
            }
        }
        if !out.contains(&"global") {
            out.push("global");
        }
        out
    }
}

/// Resolves a virtual key (the bearer token presented to the proxy) into an
/// identity. Missing/invalid credentials fail closed; without an installed
/// host secret every request is refused, never attributed to global.
pub fn resolve_identity(virtual_key: Option<&str>) -> Identity {
    let Some(secret) = ATTRIBUTION_SECRET.get() else {
        return rejected_identity("proxy attribution secret is unavailable");
    };
    if let Some(key) = virtual_key
        && let Ok(a) = attribution::verify(key, secret, crate::shared::now_ms())
    {
        return Identity {
            scope: if a.scope.is_empty() {
                "global".to_string()
            } else {
                a.scope
            },
            agent_scope: a.agent,
            workspace: a.workspace,
            zone: a.zone,
            upstream: a.upstream,
            rejected: None,
        };
    }
    rejected_identity(if virtual_key.is_none() {
        "missing proxy attribution key"
    } else {
        "invalid or expired proxy attribution key"
    })
}

/// Why a usage-snapshot push was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsagePushRefusal {
    /// No host secret is installed, or the credential is missing or invalid.
    Unauthenticated(&'static str),
    /// A valid inference attribution key: authenticated, but not the host.
    NotHost,
}

/// Authorizes a usage-snapshot push. Only the host-derived usage-push token
/// is accepted; a signed attribution key, which every routed agent holds,
/// is refused because the snapshot steers lane ordering for all callers.
pub fn authorize_usage_push(credential: Option<&str>) -> Result<(), UsagePushRefusal> {
    let Some(secret) = ATTRIBUTION_SECRET.get() else {
        return Err(UsagePushRefusal::Unauthenticated(
            "proxy attribution secret is unavailable",
        ));
    };
    let Some(credential) = credential else {
        return Err(UsagePushRefusal::Unauthenticated(
            "missing usage push token",
        ));
    };
    if attribution::verify_usage_push_token(secret, credential) {
        Ok(())
    } else if attribution::verify(credential, secret, crate::shared::now_ms()).is_ok() {
        Err(UsagePushRefusal::NotHost)
    } else {
        Err(UsagePushRefusal::Unauthenticated(
            "invalid usage push token",
        ))
    }
}

fn rejected_identity(reason: &str) -> Identity {
    Identity {
        rejected: Some(reason.to_string()),
        ..Identity::global()
    }
}

/// The verdict of a pre-routing budget check.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetVerdict {
    /// Proceed normally.
    Allow,
    /// Refuse the request (cap hit or kill-switch); carries a client-facing reason.
    Refuse(String),
    /// Over the cap — proceed but prefer a cheaper tier where possible.
    Downgrade,
    /// The budget state could not be read, so neither the kill-switch nor a cap
    /// can be ruled out. The request is refused (fail closed) as a service
    /// error rather than a budget breach; carries a client-facing reason.
    Unavailable(String),
}

/// Reads the current (window-aware) spend for a scope at `now_ms`.
///
/// Three cases all resolve to *zero spend* (i.e. nothing to enforce against):
/// * no state row yet — a scope's first-ever request;
/// * a lapsed rolling window (`now - anchor >= window_len`) — the accumulated
///   spend belongs to the previous period and the anchor advances on the next
///   [`record_spend`], so the new window starts empty;
/// * the boundary itself (`now - anchor == window_len`) — the window is
///   half-open `[anchor, anchor + window_len)`, so the boundary tick is already
///   the next window. `add_model_proxy_spend` re-anchors on the same `>=`.
///
/// `window_len_ms == 0` means "cumulative": the window never lapses.
///
/// `Ok(None)` is strictly "no state row". A poisoned DB lock or a failed read
/// is `Err`: the row may exist with `killed = 1` or spend over a cap, so the
/// caller must not treat it as an absent row.
fn current_spend(
    db: &SharedDb,
    scope: &str,
    window_len_ms: i64,
    now_ms: i64,
) -> Result<Option<(i64, f64, bool)>, String> {
    let row = db
        .lock()
        .map_err(|e| format!("db lock poisoned: {e}"))?
        .model_proxy_budget_state(scope)
        .map_err(|e| format!("budget state read failed: {e:#}"))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let lapsed = window_lapsed(window_len_ms, row.window_start_ms, now_ms);
    let (tokens, cost) = if lapsed {
        (0, 0.0)
    } else {
        (row.spent_tokens, row.spent_cost)
    };
    Ok(Some((tokens, cost, row.killed)))
}

/// Checks the kill-switch and configured caps along the identity's rollup chain
/// (scope → workspace → zone → global). A member request is refused by any
/// enclosing cap even when under its own. The kill-switch always refuses; caps
/// refuse or downgrade per `settings.on_breach`.
///
/// Fails closed: when a scope's state cannot be read the verdict is
/// [`BudgetVerdict::Unavailable`] whatever `on_breach` says, because the
/// kill-switch is honored under every policy (and with enforcement off) and an
/// unreadable row cannot be shown to be un-killed.
pub fn check_budget(
    db: &SharedDb,
    settings: &BudgetSettings,
    identity: &Identity,
    now_ms: i64,
) -> BudgetVerdict {
    if let Some(reason) = &identity.rejected {
        return BudgetVerdict::Refuse(reason.clone());
    }
    let mut downgrade = false;
    for scope in identity.budget_scopes() {
        let (spent_tokens, spent_cost, killed) = match current_spend(
            db,
            scope,
            settings.window_len_ms,
            now_ms,
        ) {
            Ok(Some(state)) => state,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(
                    target: "thegn::proxy",
                    scope = %scope,
                    error = %error,
                    "budget state unreadable: request refused (kill-switch and caps cannot be checked)"
                );
                return BudgetVerdict::Unavailable(format!(
                    "budget state unavailable for scope '{scope}'"
                ));
            }
        };
        // The manual kill-switch is honored even when enforcement is off.
        if killed {
            return BudgetVerdict::Refuse(format!("budget kill-switch active for scope '{scope}'"));
        }
        if !settings.enabled {
            continue;
        }
        let Some((tok_cap, cost_cap)) = settings.scopes.get(scope) else {
            continue;
        };
        let breached = cap_breaches(spent_tokens, spent_cost, *tok_cap, *cost_cap);
        if breached.any() {
            if settings.refuses() {
                return BudgetVerdict::Refuse(format!("budget cap reached for scope '{scope}'"));
            } else if settings.downgrades() {
                downgrade = true;
            }
            // warn: never blocks (the alert is raised by the shell from the
            // audit rows); keep scanning enclosing scopes so a kill-switch is
            // still honored.
        }
    }
    if downgrade {
        BudgetVerdict::Downgrade
    } else {
        BudgetVerdict::Allow
    }
}

/// Attributes spend along the identity's rollup chain (scope → workspace → zone
/// → global, deduped), advancing each scope's rolling-window anchor as needed.
///
/// The timestamp is the caller's, not a fresh `now_ms()` read: a request's
/// budget check and its spend record must land in the SAME window, or spend
/// anchored on one timeline gets judged on another (and the window arithmetic
/// stops being testable at all). [`crate::shared::now_ms`] is what production
/// callers pass.
pub fn record_spend(
    db: &SharedDb,
    settings: &BudgetSettings,
    identity: &Identity,
    tokens: i64,
    cost: f64,
    now_ms: i64,
) {
    let guard = match db.lock() {
        Ok(g) => g,
        Err(e) => {
            // fail-open by decision: see the per-scope write below — a spend the
            // proxy cannot record must not take the proxy down with it.
            tracing::warn!(
                target: "thegn::proxy",
                scope = %identity.scope,
                error = %e,
                "budget spend not recorded: db lock poisoned (caps under-count)"
            );
            return;
        }
    };
    for scope in identity.budget_scopes() {
        // fail-open by decision: this write is what ENFORCES the rolling window,
        // so a failure means the spend goes uncounted and the cap trips late (or
        // never). We still do not refuse the request — availability over
        // enforcement, the same MemoryHigh-not-MemoryMax posture the rest of the
        // repo takes — but the miss is never silent.
        if let Err(e) =
            guard.add_model_proxy_spend(scope, tokens, cost, now_ms, settings.window_len_ms)
        {
            tracing::warn!(
                target: "thegn::proxy",
                scope = %scope,
                tokens,
                cost,
                error = %e,
                "budget spend not recorded: caps under-count for this scope"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use thegn_core::config_model_proxy::BudgetBreach;
    use thegn_core::db::Db;

    fn db() -> SharedDb {
        Arc::new(Mutex::new(Db::open_memory().unwrap()))
    }

    fn settings(
        on_breach: BudgetBreach,
        scopes: &[(&str, Option<i64>, Option<f64>)],
    ) -> BudgetSettings {
        BudgetSettings {
            enabled: true,
            on_breach,
            window_len_ms: 0,
            scopes: scopes
                .iter()
                .map(|(s, t, c)| (s.to_string(), (*t, *c)))
                .collect(),
        }
    }

    fn key(scope: &str, workspace: Option<&str>, zone: Option<&str>) -> String {
        attribution::encode_signed(
            &attribution::AttributionScope {
                scope: scope.into(),
                agent: None,
                workspace: workspace.map(String::from),
                zone: zone.map(String::from),
                upstream: None,
                nonce: "n".into(),
                exp_ms: None,
            },
            TEST_ATTRIBUTION_SECRET,
            crate::shared::now_ms() + 60_000,
        )
    }

    fn install_test_secret() {
        install_test_attribution_secret();
    }

    #[test]
    fn invalid_missing_expired_and_unsigned_keys_refuse() {
        install_test_secret();
        let db = db();
        let settings = BudgetSettings::default();
        for key in [Some("garbage"), None, Some("mpk_7b")] {
            let id = resolve_identity(key);
            assert!(id.rejected.is_some());
            assert!(matches!(
                check_budget(&db, &settings, &id, 0),
                BudgetVerdict::Refuse(_)
            ));
        }
        let expired = attribution::encode_signed(
            &attribution::AttributionScope {
                scope: "agent:x".into(),
                ..Default::default()
            },
            TEST_ATTRIBUTION_SECRET,
            0,
        );
        assert!(matches!(
            check_budget(&db, &settings, &resolve_identity(Some(&expired)), 0),
            BudgetVerdict::Refuse(_)
        ));
        let forged = key("worktree:/forged", None, None).replacen("mpk2_", "mpk2_f", 1);
        let wrong_secret = attribution::encode_signed(
            &attribution::AttributionScope {
                scope: "worktree:/repo".into(),
                ..Default::default()
            },
            b"wrong-secret",
            crate::shared::now_ms() + 60_000,
        );
        for token in [forged, wrong_secret] {
            assert!(matches!(
                check_budget(&db, &settings, &resolve_identity(Some(&token)), 0),
                BudgetVerdict::Refuse(_)
            ));
        }
    }

    #[test]
    fn key_resolves_full_chain() {
        install_test_secret();
        let id = resolve_identity(Some(&key(
            "worktree:/repo/wt",
            Some("workspace:/repo"),
            Some("zone:c"),
        )));
        assert_eq!(id.scope, "worktree:/repo/wt");
        assert_eq!(id.agent_scope, None);
        assert_eq!(id.workspace.as_deref(), Some("workspace:/repo"));
        assert_eq!(id.zone.as_deref(), Some("zone:c"));
        assert_eq!(
            id.budget_scopes(),
            vec!["worktree:/repo/wt", "workspace:/repo", "zone:c", "global"]
        );
        assert_eq!(id.workspace_label().as_deref(), Some("/repo"));
    }

    #[test]
    fn signed_agent_dimension_is_included_in_accounting_scopes() {
        install_test_secret();
        let token = attribution::encode_signed(
            &attribution::AttributionScope {
                scope: "worktree:/repo/wt".into(),
                agent: Some("agent:reviewer".into()),
                ..Default::default()
            },
            TEST_ATTRIBUTION_SECRET,
            crate::shared::now_ms() + 60_000,
        );
        let identity = resolve_identity(Some(&token));
        assert_eq!(identity.agent().as_deref(), Some("reviewer"));
        assert_eq!(
            identity.budget_scopes(),
            vec!["worktree:/repo/wt", "agent:reviewer", "global"]
        );
    }

    #[test]
    fn cap_refuses_or_downgrades() {
        let db = db();
        let id = Identity {
            scope: "agent:x".into(),
            ..Default::default()
        };
        record_spend(&db, &BudgetSettings::default(), &id, 0, 2.0, 0); // $2 spent
        let refuse = settings(BudgetBreach::Refuse, &[("agent:x", None, Some(1.0))]);
        assert!(matches!(
            check_budget(&db, &refuse, &id, 0),
            BudgetVerdict::Refuse(_)
        ));
        let downgrade = settings(BudgetBreach::Downgrade, &[("agent:x", None, Some(1.0))]);
        assert_eq!(
            check_budget(&db, &downgrade, &id, 0),
            BudgetVerdict::Downgrade
        );
        let warn = settings(BudgetBreach::Warn, &[("agent:x", None, Some(1.0))]);
        assert_eq!(check_budget(&db, &warn, &id, 0), BudgetVerdict::Allow);
    }

    #[test]
    fn kill_switch_refuses_even_when_disabled() {
        let db = db();
        db.lock()
            .unwrap()
            .set_model_proxy_kill_switch("global", true)
            .unwrap();
        let off = BudgetSettings::default(); // enforcement off
        assert!(matches!(
            check_budget(&db, &off, &Identity::global(), 0),
            BudgetVerdict::Refuse(_)
        ));
    }

    #[test]
    fn warn_and_downgrade_breach_do_not_mask_an_enclosing_kill_switch() {
        let db = db();
        let id = Identity {
            scope: "agent:x".into(),
            ..Default::default()
        };
        record_spend(&db, &BudgetSettings::default(), &id, 0, 2.0, 0);
        db.lock()
            .unwrap()
            .set_model_proxy_kill_switch("global", true)
            .unwrap();
        let warn = settings(BudgetBreach::Warn, &[("agent:x", None, Some(1.0))]);
        assert!(matches!(
            check_budget(&db, &warn, &id, 0),
            BudgetVerdict::Refuse(_)
        ));
        let downgrade = settings(BudgetBreach::Downgrade, &[("agent:x", None, Some(1.0))]);
        assert!(matches!(
            check_budget(&db, &downgrade, &id, 0),
            BudgetVerdict::Refuse(_)
        ));
    }

    #[test]
    fn enclosing_kill_switch_refuses_when_child_scope_breaches_softly() {
        let db = db();
        db.lock()
            .unwrap()
            .set_model_proxy_kill_switch("workspace:/repo", true)
            .unwrap();
        let id = Identity {
            scope: "agent:x".into(),
            workspace: Some("workspace:/repo".into()),
            ..Default::default()
        };
        record_spend(&db, &BudgetSettings::default(), &id, 5, 0.0, 0);
        for on_breach in [BudgetBreach::Warn, BudgetBreach::Downgrade] {
            let s = settings(on_breach, &[("agent:x", Some(1), None)]);
            assert!(
                matches!(check_budget(&db, &s, &id, 0), BudgetVerdict::Refuse(_)),
                "{on_breach:?} child breach masked the enclosing kill-switch"
            );
        }
    }

    #[test]
    fn spend_rolls_into_enclosing_scopes() {
        let db = db();
        let id = Identity {
            scope: "worktree:/repo/wt".into(),
            workspace: Some("workspace:/repo".into()),
            zone: Some("zone:c".into()),
            ..Default::default()
        };
        record_spend(&db, &BudgetSettings::default(), &id, 50, 0.25, 0);
        let g = db.lock().unwrap();
        for scope in ["worktree:/repo/wt", "workspace:/repo", "zone:c", "global"] {
            assert_eq!(
                g.model_proxy_budget_state(scope)
                    .unwrap()
                    .unwrap()
                    .spent_tokens,
                50,
                "scope {scope}"
            );
        }
    }

    #[test]
    fn enclosing_cap_refuses_member() {
        let db = db();
        let id = Identity {
            scope: "worktree:/repo/wt".into(),
            workspace: Some("workspace:/repo".into()),
            ..Default::default()
        };
        // Only the workspace has a cap, already spent past it.
        record_spend(&db, &BudgetSettings::default(), &id, 20, 0.0, 0);
        let s = settings(BudgetBreach::Refuse, &[("workspace:/repo", Some(10), None)]);
        assert!(matches!(
            check_budget(&db, &s, &id, 0),
            BudgetVerdict::Refuse(_)
        ));
    }

    #[test]
    fn no_state_row_allows_with_zero_spend() {
        // A scope's first-ever request has no accumulator row: nothing to
        // enforce against, so every cap-bearing scope in the chain allows.
        let db = db();
        let id = Identity {
            scope: "agent:fresh".into(),
            ..Default::default()
        };
        let mut s = settings(
            BudgetBreach::Refuse,
            &[("agent:fresh", Some(1), Some(0.01))],
        );
        s.window_len_ms = 1000;
        assert_eq!(check_budget(&db, &s, &id, 0), BudgetVerdict::Allow);
        assert_eq!(check_budget(&db, &s, &id, 5_000), BudgetVerdict::Allow);
    }

    #[test]
    fn window_boundary_is_the_next_window() {
        // The window is half-open [anchor, anchor + len): the last tick inside
        // it still enforces, the boundary tick itself is already the next
        // window and reads as zero spend.
        let db = db();
        let id = Identity {
            scope: "agent:b".into(),
            ..Default::default()
        };
        let mut s = settings(BudgetBreach::Refuse, &[("agent:b", Some(10), None)]);
        s.window_len_ms = 1000;
        record_spend(&db, &s, &id, 50, 0.0, 100); // anchored at t=100
        assert!(matches!(
            check_budget(&db, &s, &id, 1_099),
            BudgetVerdict::Refuse(_)
        ));
        assert_eq!(check_budget(&db, &s, &id, 1_100), BudgetVerdict::Allow);
        // …and a cumulative budget (window_len_ms = 0) never lapses.
        let mut cumulative = s.clone();
        cumulative.window_len_ms = 0;
        assert!(matches!(
            check_budget(&db, &cumulative, &id, i64::MAX),
            BudgetVerdict::Refuse(_)
        ));
    }

    #[test]
    fn lapsed_window_counts_as_zero() {
        let db = db();
        let id = Identity {
            scope: "agent:x".into(),
            ..Default::default()
        };
        let mut s = settings(BudgetBreach::Refuse, &[("agent:x", None, Some(1.0))]);
        s.window_len_ms = 1000;
        // Spend $2 anchored at t=0.
        record_spend(&db, &s, &id, 0, 2.0, 0);
        assert!(matches!(
            check_budget(&db, &s, &id, 999),
            BudgetVerdict::Refuse(_)
        ));
        // Past the window: old spend no longer counts.
        assert_eq!(check_budget(&db, &s, &id, 1000), BudgetVerdict::Allow);
    }

    /// Poisons the shared DB mutex the way a panicking holder would.
    fn poison(db: &SharedDb) {
        let held = db.clone();
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            panic!("poison the budget db lock");
        });
        assert!(holder.join().is_err());
        assert!(db.is_poisoned());
    }

    // THE-3887: a poisoned lock used to read as "no state row", admitting a
    // request past an active kill-switch.
    #[test]
    fn poisoned_db_lock_fails_closed_instead_of_bypassing_kill_switch() {
        let db = db();
        db.lock()
            .unwrap()
            .set_model_proxy_kill_switch("global", true)
            .unwrap();
        poison(&db);
        // Enforcement off: only the kill-switch is in play, and it must hold.
        assert!(matches!(
            check_budget(&db, &BudgetSettings::default(), &Identity::global(), 0),
            BudgetVerdict::Unavailable(_)
        ));
    }

    // THE-3887: the same for a `refuse` cap, and for the softer policies — the
    // kill-switch is honored under all of them, so none may fail open.
    #[test]
    fn poisoned_db_lock_fails_closed_under_every_breach_policy() {
        let db = db();
        let id = Identity {
            scope: "agent:x".into(),
            ..Default::default()
        };
        record_spend(&db, &BudgetSettings::default(), &id, 0, 2.0, 0);
        poison(&db);
        for policy in [
            BudgetBreach::Refuse,
            BudgetBreach::Downgrade,
            BudgetBreach::Warn,
        ] {
            let s = settings(policy, &[("agent:x", None, Some(1.0))]);
            assert!(
                matches!(check_budget(&db, &s, &id, 0), BudgetVerdict::Unavailable(_)),
                "{policy:?} must fail closed on an unreadable budget state"
            );
        }
    }

    // THE-3887: a SQLite read error (here: the table is gone) used to read as
    // "no state row" too.
    #[test]
    fn budget_state_read_error_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.db");
        let db: SharedDb = Arc::new(Mutex::new(Db::open_at(&path).unwrap()));
        db.lock()
            .unwrap()
            .set_model_proxy_kill_switch("global", true)
            .unwrap();
        assert!(matches!(
            check_budget(&db, &BudgetSettings::default(), &Identity::global(), 0),
            BudgetVerdict::Refuse(_)
        ));
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE model_proxy_budget_state")
            .unwrap();
        let verdict = check_budget(&db, &BudgetSettings::default(), &Identity::global(), 0);
        assert_eq!(
            verdict,
            BudgetVerdict::Unavailable("budget state unavailable for scope 'global'".into())
        );
    }

    // A scope with no row is still "nothing to enforce", not a read failure.
    #[test]
    fn missing_state_row_still_allows() {
        let db = db();
        let s = settings(BudgetBreach::Refuse, &[("global", None, Some(1.0))]);
        assert_eq!(
            check_budget(&db, &s, &Identity::global(), 0),
            BudgetVerdict::Allow
        );
    }
}
