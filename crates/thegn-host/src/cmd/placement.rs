//! `thegn placement <action>` — inspect the placement engine: the per-host
//! resource view (declared spec / reserved floors / measured sample — for
//! EVERY host, managed and independent), a pure dry-run of the broker's
//! decision for a worktree, and the recorded decision traces. Headless
//! counterpart of the (upcoming) Hosts-panel capacity rows; also the smoke
//! test's assertion surface.

use anyhow::{Context, Result};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::outln;
use thegn_core::store::{HostStore, PlacementStore};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Per-host resource view: ownership, declared spec, reserved floors +
    /// tenants, measured load, engine lane.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Pure dry-run: what would the broker decide for this worktree right
    /// now, and why was each candidate (in)eligible? No reservation is made.
    Plan {
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: super::target::WorktreeTarget,
    },
    /// Why the last spawn landed where it did (newest decision trace).
    //
    // Bespoke `--worktree` (not the shared `super::target::WorktreeTarget`):
    // its no-arg default is "the most recent decision overall", NOT the
    // current worktree, so only an explicit filter is resolved against cwd.
    Explain {
        /// Worktree path (defaults to the newest decision overall). An explicit relative path is
        /// resolved from cwd.
        #[arg(long)]
        worktree: Option<String>,
        /// Hidden legacy spelling: the trailing positional worktree.
        #[arg(value_name = "WORKTREE", hide = true, conflicts_with = "worktree")]
        worktree_pos: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Recent placement decisions.
    Events {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Compute spend ledger: show scopes, set caps, kill/unkill paid lanes.
    Budget {
        /// Scope (`global`, `zone:<name>`, `provider:<name>`); default global.
        #[arg(long, default_value = "global")]
        scope: String,
        /// Set the monthly USD cap for the scope (0 clears it).
        #[arg(long, value_parser = budget_limit)]
        set_limit: Option<f64>,
        /// Kill-switch: refuse ALL paid lanes for the scope.
        #[arg(long, conflicts_with = "unkill")]
        kill: bool,
        /// Release the kill-switch.
        #[arg(long)]
        unkill: bool,
        /// Change a scope that is neither `global`, a configured zone nor
        /// provider. Every unknown scope mutation requires this flag.
        #[arg(long)]
        force: bool,
    },
}

/// `--set-limit` parser: a finite, non-negative USD amount. Only an explicit
/// zero clears the cap; a nonzero amount that underflows to zero must not
/// silently clear it, and an infinite one must not pose as a cap.
fn budget_limit(value: &str) -> std::result::Result<f64, String> {
    let limit = value
        .parse::<f64>()
        .map_err(|_| format!("invalid USD amount {value:?}"))?;
    let significand = value.split(['e', 'E']).next().unwrap_or(value);
    let explicitly_zero = significand
        .bytes()
        .filter(|byte| byte.is_ascii_digit())
        .all(|byte| byte == b'0');
    if !limit.is_finite() || limit < 0.0 || (limit == 0.0 && !explicitly_zero) {
        return Err("the cap must be a finite USD amount >= 0 (0 clears it)".into());
    }
    Ok(limit)
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::List { json } => list(cfg, json),
        Action::Plan { json, target } => plan(cfg, target.get(), json),
        Action::Explain {
            worktree,
            worktree_pos,
            json,
        } => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            explain(explain_filter(worktree.or(worktree_pos), &cwd), json)
        }
        Action::Events { limit } => events(limit),
        Action::Budget {
            scope,
            set_limit,
            kill,
            unkill,
            force,
        } => budget(cfg, &scope, set_limit, kill, unkill, force),
    }
}

/// `placement explain`'s worktree filter in the form `placement_events` rows
/// are keyed by, so `--worktree .` matches the recorded absolute path.
fn explain_filter(worktree: Option<String>, cwd: &std::path::Path) -> Option<String> {
    worktree.map(|w| {
        super::absolute_worktree_arg(&w, cwd)
            .to_string_lossy()
            .into_owned()
    })
}

/// Whether anything can charge `scope`: `global`, `zone:<configured zone>`, or
/// `provider:<provider>` of an autoscale lane or a cloud host.
fn budget_scope_configured(cfg: &Config, scope: &str) -> bool {
    if scope == "global" {
        return true;
    }
    if let Some(zone) = scope.strip_prefix("zone:") {
        return cfg.zone.contains_key(zone);
    }
    if let Some(provider) = scope.strip_prefix("provider:") {
        return !provider.trim().is_empty()
            && (cfg
                .placement
                .autoscale
                .managed
                .iter()
                .any(|t| t.provider.trim() == provider)
                || cfg
                    .host
                    .values()
                    .any(|h| h.cloud.provider.trim() == provider));
    }
    false
}

/// Terminal-safe display of text from config, the state DB or argv: redact
/// secret-shaped values and neutralize controls and bidi/invisible formats.
fn safe_text(text: &str) -> String {
    let redacted = thegn_core::log_redact::redact_text_line(text);
    thegn_core::terminal_text::display_text(&redacted).into_owned()
}

/// Pretty JSON for terminal display with control and format characters escaped
/// inside strings, keeping the parsed value unchanged.
fn terminal_safe_json<T: serde::Serialize + ?Sized>(value: &T) -> Result<String> {
    let json = serde_json::to_string_pretty(value)?;
    Ok(thegn_core::pipeline_report::json_terminal_safe(&json).into_owned())
}

/// One candidate row, sanitizing each untrusted field before it is placed next
/// to the CLI's fixed `host: outcome` wording.
fn candidate_line(host: &str, outcome: &str) -> String {
    format!("  {}: {}", safe_text(host), safe_text(outcome))
}

fn budget(
    cfg: &Config,
    scope: &str,
    set_limit: Option<f64>,
    kill: bool,
    unkill: bool,
    force: bool,
) -> Result<()> {
    use thegn_core::store::ComputeLedgerStore;
    let mutating = set_limit.is_some() || kill || unkill;
    if mutating && !force && !budget_scope_configured(cfg, scope) {
        let safe_scope = thegn_svc::lsp::sanitize_for_terminal(&format!("{scope:?}"));
        return Err(crate::public_refusal(format!(
            "placement: unknown budget scope {safe_scope}; expected `global`, `zone:<configured zone>` or `provider:<configured provider>`; pass --force to change it"
        )));
    }
    let db = Db::open()?;
    let now_ms = thegn_core::util::now_ms();
    // Config-declared caps land first (the zone-CLI idiom), so `show` is live.
    thegn_core::zone::sync_compute_budget_caps(cfg, &db);
    if let Some(limit) = set_limit {
        let cap = (limit > 0.0).then_some(limit);
        db.set_compute_budget_limits(scope, "monthly", cap, 0)?;
        let cap = cap
            .map(|c| format!("{c:.2} USD/mo"))
            .unwrap_or("cleared".into());
        let label = safe_text(scope);
        outln!("{label}: cap {cap}");
    }
    if kill {
        db.set_compute_kill_switch(scope, true)?;
        let label = safe_text(scope);
        outln!("{label}: kill-switch ON (all paid lanes refused)");
    }
    if unkill {
        db.set_compute_kill_switch(scope, false)?;
        let label = safe_text(scope);
        outln!("{label}: kill-switch off");
    }
    db.recover_compute_budget_window(scope, now_ms)?;
    match db.compute_budget(scope)? {
        Some(b) => {
            let limit = b
                .limit_cost
                .map(|l| format!("{l:.2}"))
                .unwrap_or("none".into());
            let label = safe_text(&b.scope);
            outln!(
                "{label}: spent {} USD / cap {limit}  killed: {}",
                budget_spend_for_display(&b, now_ms),
                b.killed,
            );
        }
        None => {
            let label = safe_text(scope);
            outln!("{label}: no spend recorded");
        }
    }
    // Live meters give the "what is billing right now" answer.
    for m in db.live_compute_meters()? {
        let provider = if m.rate_hourly == 0.0 {
            "unpriced"
        } else {
            &m.provider
        };
        outln!(
            "  meter {}  {}  {:.4} USD/h  ({})",
            safe_text(&m.resource),
            safe_text(&m.category),
            m.rate_hourly,
            safe_text(provider),
        );
    }
    Ok(())
}

fn budget_spend_for_display(budget: &thegn_core::store::ComputeBudgetRow, now_ms: i64) -> String {
    format!(
        "{:.2}",
        thegn_core::db_compute::current_compute_spend(budget, now_ms)
    )
}

/// One row of the unified resource view, JSON-shaped for scripting.
#[derive(serde::Serialize)]
struct HostView {
    host: String,
    ownership: String,
    state: String,
    /// Declared spec (`null` = unknown ⇒ dedicated-only, never packed).
    spec: Option<serde_json::Value>,
    reserved: serde_json::Value,
    tenants: Vec<String>,
    /// Latest observational sample (display + ranking hints).
    measured: Option<serde_json::Value>,
    /// Engine lane (`provider/template`) for engine-created hosts, else "".
    lane: String,
    /// Effective co-tenancy trust class (one notch down for unattested
    /// user-owned hosts; "unprobed" until a runtime probe ran).
    trust: String,
}

fn list(cfg: &Config, json: bool) -> Result<()> {
    let db = Db::open()?;
    let mut views = Vec::new();
    for (name, hc) in &cfg.host {
        if hc.reach == thegn_core::host_config::HostReach::Cloud {
            continue; // provider templates are spillover, not machines
        }
        let Some(binding) = cfg.host_binding(name) else {
            continue;
        };
        let id = binding.id.clone();
        let row = db
            .host_get(&id)
            .with_context(|| format!("placement: could not read host {id}'s recorded state"))?;
        let cap = db
            .capacity_get(&id)
            .with_context(|| format!("placement: could not read host {id}'s capacity record"))?;
        let reserved = db
            .reserved_totals(&id)
            .with_context(|| format!("placement: could not read host {id}'s reserved totals"))?;
        let tenants = db
            .tenants_of(&id)
            .with_context(|| format!("placement: could not read host {id}'s placement tenants"))?;
        let spec = cap.as_ref().and_then(|c| c.spec).or(binding.declared_spec);
        let ownership = cap
            .as_ref()
            .map(|c| c.ownership)
            .unwrap_or(thegn_core::capacity::HostOwnership::Independent);
        let trust = match row.as_ref().and_then(|r| r.caps.as_ref()) {
            Some(caps) => {
                thegn_core::trust_class::effective_class(caps, ownership, hc.trust_egress_enforced)
                    .to_string()
            }
            None => "unprobed".to_string(),
        };
        views.push(HostView {
            host: id.to_string(),
            ownership: cap
                .as_ref()
                .map(|c| c.ownership.as_str())
                .unwrap_or("independent")
                .to_string(),
            state: row
                .as_ref()
                .and_then(|r| r.state.durable_tag())
                .unwrap_or("unknown")
                .to_string(),
            spec: spec.map(|s| serde_json::json!({ "cpu_milli": s.cpu_milli, "mem_mb": s.mem_mb })),
            reserved: serde_json::json!({
                "cpu_milli": reserved.cpu_milli,
                "mem_mb": reserved.mem_mb,
                "tenants": reserved.tenants,
            }),
            tenants: tenants
                .iter()
                .map(|t| format!("{} ({})", t.sandbox, t.mode.as_str()))
                .collect(),
            measured: cap.as_ref().and_then(|c| c.measured).map(|m| {
                serde_json::json!({
                    "cpu_milli": m.cpu_milli, "mem_mb": m.mem_mb, "at": m.at
                })
            }),
            trust,
            lane: cap
                .map(|c| {
                    if c.template.is_empty() {
                        String::new()
                    } else {
                        format!("{}/{}", c.provider, c.template)
                    }
                })
                .unwrap_or_default(),
        });
    }
    if json {
        outln!("{}", terminal_safe_json(&views)?);
        return Ok(());
    }
    if views.is_empty() {
        outln!("(no hosts — define [host.<name>] entries or enable autoscale)");
    }
    for v in views {
        let spec = v
            .spec
            .as_ref()
            .map(|s| {
                format!(
                    "{:.1} cpu / {} MiB",
                    s["cpu_milli"].as_u64().unwrap_or(0) as f64 / 1000.0,
                    s["mem_mb"].as_u64().unwrap_or(0)
                )
            })
            .unwrap_or_else(|| "unknown size".into());
        let lane = if v.lane.is_empty() {
            String::new()
        } else {
            format!("  [{}]", safe_text(&v.lane))
        };
        outln!(
            "{}  {}  {}  trust: {}  spec: {}  reserved: {:.1} cpu / {} MiB ({} tenant(s)){}",
            safe_text(&v.host),
            safe_text(&v.ownership),
            safe_text(&v.state),
            safe_text(&v.trust),
            spec,
            v.reserved["cpu_milli"].as_u64().unwrap_or(0) as f64 / 1000.0,
            v.reserved["mem_mb"].as_u64().unwrap_or(0),
            v.reserved["tenants"].as_u64().unwrap_or(0),
            lane,
        );
        for t in &v.tenants {
            outln!("    · {}", safe_text(t));
        }
        if let Some(m) = &v.measured {
            outln!(
                "    measured: {:.1} cpu / {} MiB (at {})",
                m["cpu_milli"].as_u64().unwrap_or(0) as f64 / 1000.0,
                m["mem_mb"].as_u64().unwrap_or(0),
                m["at"].as_i64().unwrap_or(0),
            );
        }
    }
    Ok(())
}

fn plan(cfg: &Config, worktree: Option<String>, json: bool) -> Result<()> {
    // Resolve like every other worktree-scoped verb (explicit → $THEGN_WORKTREE
    // → git toplevel → cwd) — previously a bespoke raw-cwd default.
    let wt = super::resolve_worktree(worktree)
        .to_string_lossy()
        .into_owned();
    let out = crate::placement_flow::plan(cfg, &wt)?;
    if json {
        outln!("{}", terminal_safe_json(&out)?);
    } else {
        match &out {
            Some(p) => {
                outln!(
                    "decision: {} → {}",
                    safe_text(&p.decision),
                    safe_text(&p.chosen)
                );
                for c in &p.candidates {
                    outln!("{}", candidate_line(&c.host, &c.outcome));
                }
            }
            None => {
                outln!(
                    "(placement engine off or not applicable for {})",
                    safe_text(&wt)
                );
            }
        }
    }
    Ok(())
}

fn explain(worktree: Option<String>, json: bool) -> Result<()> {
    let db = Db::open()?;
    let events = db.placement_events(worktree.as_deref(), 1)?;
    let Some(e) = events.first() else {
        outln!("(no placement decisions recorded)");
        return Ok(());
    };
    if json {
        super::emit_json(&serde_json::json!({
            "ts": e.ts, "worktree": e.worktree, "decision": e.decision,
            "chosen": e.chosen,
            "candidates": serde_json::from_str::<serde_json::Value>(&e.trace_json)
                .unwrap_or(serde_json::Value::Null),
        }))?;
        return Ok(());
    }
    let chosen = if e.chosen.is_empty() {
        "-".to_owned()
    } else {
        safe_text(&e.chosen)
    };
    outln!(
        "{}  {} → {chosen}  ({})",
        safe_text(&e.worktree),
        safe_text(&e.decision),
        thegn_core::util::age(e.ts),
    );
    if let Ok(cands) = serde_json::from_str::<Vec<serde_json::Value>>(&e.trace_json) {
        for c in cands {
            outln!(
                "{}",
                candidate_line(
                    c["host"].as_str().unwrap_or("?"),
                    c["outcome"].as_str().unwrap_or("?")
                )
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::budget_spend_for_display;
    use thegn_core::store::ComputeBudgetRow;

    #[test]
    fn terminal_safe_text_and_json_neutralize_controls() {
        let hostile = "host\u{1b}[2J\u{202e} --token supersecret";
        let text = super::safe_text(&format!("row {hostile}"));
        let sensitive = |value: &str| {
            value
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive)
        };
        assert!(!sensitive(&text));
        assert!(text.contains(thegn_core::log_redact::REDACTED));
        assert!(!text.contains("supersecret"));

        let value = serde_json::json!({
            "host": hostile,
            "worktree": "/wt/\u{202e}evil"
        });
        let json = super::terminal_safe_json(&value).unwrap();
        let json_sensitive = |value: &str| {
            value
                .chars()
                .any(|ch| ch != '\n' && thegn_core::terminal_text::is_terminal_sensitive(ch))
        };
        assert!(!json_sensitive(&json), "{json:?}");
        assert!(!json.contains('\u{202e}'), "{json:?}");
        assert!(json.contains("\\u202e"), "{json:?}");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, value);
    }

    #[test]
    fn candidate_line_keeps_outcome_for_sensitive_looking_host() {
        assert_eq!(
            super::candidate_line("cookie", "packed"),
            "  cookie: packed"
        );
        let hostile = "host\u{1b}[2J\u{202e} --token supersecret";
        let line = super::candidate_line("cookie", hostile);
        assert!(line.starts_with("  cookie: "), "{line:?}");
        assert!(
            !line
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive),
            "{line:?}"
        );
        assert!(line.contains(thegn_core::log_redact::REDACTED), "{line:?}");
        assert!(!line.contains("supersecret"), "{line:?}");
    }

    #[test]
    fn budget_display_uses_zero_spend_after_an_expired_breach() {
        let budget = ComputeBudgetRow {
            scope: "global".into(),
            period: "monthly".into(),
            spent_cost: 12.0,
            limit_cost: Some(10.0),
            reset_ms: 100,
            killed: false,
        };

        assert_eq!(budget_spend_for_display(&budget, 100), "0.00");
    }
}

fn events(limit: usize) -> Result<()> {
    let db = Db::open()?;
    let events = db.placement_events(None, limit)?;
    if events.is_empty() {
        outln!("(no placement decisions recorded)");
    }
    for e in events {
        let chosen = if e.chosen.is_empty() {
            "-".to_owned()
        } else {
            safe_text(&e.chosen)
        };
        outln!(
            "{}  {}  {} → {chosen}",
            thegn_core::util::age(e.ts),
            safe_text(&e.worktree),
            safe_text(&e.decision),
        );
    }
    Ok(())
}

#[cfg(test)]
mod explain_tests {
    use super::{budget_scope_configured, explain_filter};
    use thegn_core::config::Config;

    #[test]
    fn explain_filter_makes_a_relative_worktree_absolute() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        #[expect(clippy::disallowed_methods)]
        let output = thegn_core::util::git_cmd(&repo)
            .args(["-c", "commit.gpgsign=false", "init", "-q"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let sub = repo.join("src");
        std::fs::create_dir(&sub).unwrap();
        let canon = repo.canonicalize().unwrap();
        assert_eq!(
            explain_filter(Some(".".into()), &sub),
            Some(canon.to_string_lossy().into_owned())
        );
        assert_eq!(
            explain_filter(Some("/wt/a".into()), t.path()),
            Some("/wt/a".into())
        );
        assert_eq!(explain_filter(None, t.path()), None);
    }

    #[test]
    fn budget_scope_must_name_something_that_is_charged() {
        let cfg: Config = toml::from_str(
            r#"
            [zone.clientA]
            [[placement.autoscale.managed]]
            provider = "hetzner"
            size = "cx32"
            "#,
        )
        .unwrap();
        assert!(budget_scope_configured(&cfg, "global"));
        assert!(budget_scope_configured(&cfg, "zone:clientA"));
        assert!(budget_scope_configured(&cfg, "provider:hetzner"));
        assert!(!budget_scope_configured(&cfg, "zone:typo"));
        assert!(!budget_scope_configured(&cfg, "provider:typo"));
        assert!(!budget_scope_configured(&cfg, "provider:"));
        assert!(!budget_scope_configured(&cfg, "globl"));
    }
}

#[cfg(test)]
mod budget_parse_tests {
    use clap::Parser as _;

    fn parse(args: &[&str]) -> Result<crate::Cli, clap::Error> {
        let mut argv = vec!["thegn", "placement", "budget"];
        argv.extend_from_slice(args);
        crate::Cli::try_parse_from(argv)
    }

    fn set_limit(args: &[&str]) -> Option<f64> {
        match parse(args).expect("budget arguments parse").command {
            Some(crate::Command::Placement {
                action: super::Action::Budget { set_limit, .. },
            }) => set_limit,
            _ => panic!("expected placement budget"),
        }
    }

    #[test]
    fn budget_refuses_kill_and_unkill_together() {
        assert!(parse(&["--kill", "--unkill"]).is_err());
        assert!(parse(&["--kill"]).is_ok());
        assert!(parse(&["--unkill"]).is_ok());
    }

    #[test]
    fn budget_set_limit_refuses_negative_and_non_finite_amounts() {
        for bad in ["-5", "NaN", "inf", "-inf", "abc", "1e-400", "-1e-400"] {
            assert!(
                parse(&[&format!("--set-limit={bad}")]).is_err(),
                "{bad} must not parse"
            );
        }
        assert_eq!(set_limit(&["--set-limit", "0"]), Some(0.0));
        assert_eq!(set_limit(&["--set-limit=-0"]), Some(-0.0));
        assert_eq!(set_limit(&["--set-limit", "12.5"]), Some(12.5));
    }
}

#[cfg(test)]
mod budget_config_precedence_tests {
    use super::budget;
    use thegn_core::store::ComputeLedgerStore;

    #[test]
    fn next_budget_sync_restores_configured_global_and_zone_caps_after_cli_override() {
        let _state = crate::testenv::IsolatedState::new();
        let mut cfg = thegn_core::config::Config::default();
        cfg.placement.max_monthly_spend = 10.0;
        cfg.zone.insert(
            "clientA".into(),
            thegn_core::zone::ZoneConfig {
                budget: Some(thegn_core::zone::ZoneBudget {
                    limit_compute_cost: Some(15.0),
                }),
                ..thegn_core::zone::ZoneConfig::default()
            },
        );

        budget(&cfg, "global", Some(99.0), false, false, false).unwrap();
        let db = thegn_core::db::Db::open().unwrap();
        assert_eq!(
            db.compute_budget("global").unwrap().unwrap().limit_cost,
            Some(99.0)
        );

        budget(&cfg, "global", None, false, false, false).unwrap();
        assert_eq!(
            db.compute_budget("global").unwrap().unwrap().limit_cost,
            Some(10.0)
        );

        budget(&cfg, "zone:clientA", Some(99.0), false, false, false).unwrap();
        assert_eq!(
            db.compute_budget("zone:clientA")
                .unwrap()
                .unwrap()
                .limit_cost,
            Some(99.0)
        );
        budget(&cfg, "zone:clientA", None, false, false, false).unwrap();
        assert_eq!(
            db.compute_budget("zone:clientA")
                .unwrap()
                .unwrap()
                .limit_cost,
            Some(15.0)
        );

        cfg.placement.max_monthly_spend = 0.0;
        budget(&cfg, "global", Some(99.0), false, false, false).unwrap();
        assert_eq!(
            db.compute_budget("global").unwrap().unwrap().limit_cost,
            Some(99.0)
        );
        budget(&cfg, "global", None, false, false, false).unwrap();
        assert_eq!(
            db.compute_budget("global").unwrap().unwrap().limit_cost,
            None
        );

        cfg.zone.get_mut("clientA").unwrap().budget = None;
        budget(&cfg, "zone:clientA", Some(99.0), false, false, false).unwrap();
        assert_eq!(
            db.compute_budget("zone:clientA")
                .unwrap()
                .unwrap()
                .limit_cost,
            Some(99.0)
        );
        budget(&cfg, "zone:clientA", None, false, false, false).unwrap();
        assert_eq!(
            db.compute_budget("zone:clientA")
                .unwrap()
                .unwrap()
                .limit_cost,
            None
        );
    }
}
