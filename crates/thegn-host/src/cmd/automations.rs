//! `thegn automations` — inspect trusted rules and dry-run an event fixture.
//!
//! `test` is intentionally pure: it loads effective global/profile config,
//! deserializes a caller-supplied event, and invokes `thegn_core::automation::evaluate`
//! with empty ledger state. It never opens SQLite and never dispatches work.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::Serialize;
use thegn_core::automation::{AutomationEvent, EvaluationDecision, EvaluationState, evaluate};
use thegn_core::automation_autonomy::Autonomy;
use thegn_core::automation_schedule::Schedule;
use thegn_core::config::Config;
use thegn_core::store::AutomationStore;

/// Largest rule file `add --file` reads.
const MAX_RULE_BYTES: u64 = 64 * 1024;
/// `automations test --fixture` cap; one event is far smaller than this.
const MAX_FIXTURE_BYTES: u64 = 64 * 1024;

#[derive(Subcommand, Clone)]
pub enum Action {
    /// List trusted global/profile automation rules and recent outcomes.
    List {
        /// Emit one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Purely evaluate one named rule against a JSON event fixture.
    Test {
        /// Stable rule name from `[[automations.rules]]`.
        rule: String,
        /// JSON event supplied inline (exclusive with `--fixture`).
        #[arg(long, conflicts_with = "fixture", required_unless_present = "fixture")]
        event: Option<String>,
        /// Path to a JSON event fixture (exclusive with `--event`).
        #[arg(long, conflicts_with = "event", required_unless_present = "event")]
        fixture: Option<PathBuf>,
        /// Evaluation clock in Unix seconds; defaults to the fixture timestamp.
        #[arg(long)]
        at: Option<i64>,
        /// Emit one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Store one rule through the daemon. CLI-added rules are Lead-class:
    /// restricted actions, never `merge`, `pipeline.start` only at `propose`.
    /// Trusted rules belong in `[[automations.rules]]` in config.toml.
    Add {
        /// TOML (or `.json`) file shaped like one `[[automations.rules]]` entry.
        #[arg(
            long,
            value_name = "PATH",
            conflicts_with = "json_rule",
            required_unless_present = "json_rule"
        )]
        file: Option<PathBuf>,
        /// The rule as an inline JSON object (exclusive with `--file`).
        #[arg(
            long = "json",
            value_name = "RULE",
            conflicts_with = "file",
            required_unless_present = "file"
        )]
        json_rule: Option<String>,
    },
    /// Remove a stored (Lead-class) rule; config rules are read-only.
    Rm {
        /// Rule name.
        rule: String,
    },
    /// Show recent audited automation runs, newest first.
    Runs {
        /// Only this rule.
        rule: Option<String>,
        /// Maximum rows.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Emit one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Turn on the automations kill switch: every rule is audited as paused
    /// (same switch as `thegn lead pause`, which also kills sessions).
    Pause {
        /// Also kill automation-started and Lead-opened sessions.
        #[arg(long)]
        kill_sessions: bool,
        /// Print JSON `{halted, flag_set, killed, failure?, error?}`.
        #[arg(long)]
        json: bool,
    },
    /// Turn off the automations kill switch (operator only; same as
    /// `thegn lead resume`).
    Resume,
}

/// The `automations.runs` row fields the table and `--json` show.
#[derive(Debug, Default, Serialize, serde::Deserialize)]
#[serde(default)]
struct RunView {
    rule_id: String,
    trigger_kind: String,
    action_cap: String,
    outcome: String,
    skip_reason: Option<String>,
    error: Option<String>,
    started_at: i64,
    autonomy: Option<String>,
    headless_capability_code: Option<thegn_core::agent_task::HeadlessCapabilityCode>,
}

#[derive(Debug, Serialize)]
struct RuleRow {
    name: String,
    enabled: bool,
    trusted_layer: &'static str,
    event: String,
    action: String,
    schedule: Option<String>,
    autonomy: String,
    inert_reason: Option<String>,
    recent_outcome: Option<String>,
}

/// The kill-switch request an `automations` verb stands for (`None` for other
/// verbs).
pub(crate) fn pause_args(action: &Action) -> Option<super::lead::PauseArgs> {
    match *action {
        Action::Pause {
            kill_sessions,
            json,
        } => Some(super::lead::PauseArgs {
            kill_sessions,
            json,
        }),
        _ => None,
    }
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    if let Some(args) = pause_args(&action) {
        return super::lead::pause(args);
    }
    match action {
        Action::List { json } => list(cfg, json),
        Action::Test {
            rule,
            event,
            fixture,
            at,
            json,
        } => test(cfg, &rule, event, fixture, at, json),
        Action::Add { file, json_rule } => add(file, json_rule),
        Action::Rm { rule } => rm(&rule),
        Action::Runs { rule, limit, json } => runs(rule, limit, json),
        Action::Pause { .. } => unreachable!("handled by pause_args"),
        Action::Resume => super::lead::resume(),
    }
}

/// Decode a rule file (`.json` by extension, otherwise TOML) or inline JSON
/// into the JSON object `automations.put` takes as `rule`.
fn decode_rule(raw: &str, json: bool) -> Result<serde_json::Value> {
    let value: serde_json::Value = if json {
        serde_json::from_str(raw).context("parse rule JSON")?
    } else {
        let table: toml::Value = toml::from_str(raw).context("parse rule TOML")?;
        serde_json::to_value(table).context("convert rule TOML")?
    };
    anyhow::ensure!(value.is_object(), "a rule must be an object");
    Ok(value)
}

/// Read at most [`MAX_RULE_BYTES`]; a larger file is refused, not truncated.
fn read_rule_file(path: &Path) -> Result<String> {
    read_capped(path, "rule file", MAX_RULE_BYTES)
}

/// Read at most [`MAX_FIXTURE_BYTES`] of an event fixture; a larger file (or
/// an endless one such as `/dev/zero`) is refused, not truncated.
fn read_fixture_file(path: &Path) -> Result<String> {
    read_capped(path, "automation fixture", MAX_FIXTURE_BYTES)
}

fn read_capped(path: &Path, what: &str, cap: u64) -> Result<String> {
    let file =
        std::fs::File::open(path).with_context(|| format!("read {what} {}", path.display()))?;
    let mut buf = Vec::new();
    file.take(cap + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("read {what} {}", path.display()))?;
    anyhow::ensure!(
        buf.len() as u64 <= cap,
        "{what} {} exceeds {} bytes",
        path.display(),
        cap
    );
    String::from_utf8(buf).with_context(|| format!("{what} is not UTF-8"))
}

fn call_daemon(path: &'static str, body: serde_json::Value) -> Result<serde_json::Value> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        crate::automation_executor::client()
            .await?
            .call_raw("POST", path, Some(body))
            .await
    })
}

fn add(file: Option<PathBuf>, json_rule: Option<String>) -> Result<()> {
    let rule = match (file, json_rule) {
        (Some(path), None) => {
            let is_json = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
            decode_rule(&read_rule_file(&path)?, is_json)?
        }
        (None, Some(raw)) => decode_rule(&raw, true)?,
        _ => unreachable!("clap enforces exactly one rule source"),
    };
    let reply = call_daemon("/v1/automations/put", serde_json::json!({ "rule": rule }))?;
    let id = reply.get("id").and_then(|v| v.as_str()).unwrap_or("?");
    thegn_core::outln!("stored rule {id}");
    if let Some(reason) = reply.get("inert_reason").and_then(|v| v.as_str()) {
        thegn_core::outln!("inert: {reason}");
    }
    thegn_core::outln!("stored as a Lead-class rule; trusted rules belong in config.toml");
    Ok(())
}

fn rm(rule: &str) -> Result<()> {
    let reply = call_daemon("/v1/automations/rm", serde_json::json!({ "name": rule }))?;
    let id = reply.get("id").and_then(|v| v.as_str()).unwrap_or(rule);
    thegn_core::outln!("removed rule {id}");
    Ok(())
}

fn runs(rule: Option<String>, limit: Option<usize>, json: bool) -> Result<()> {
    let reply = call_daemon(
        "/v1/automations/runs",
        serde_json::json!({ "rule": rule, "limit": limit }),
    )?;
    let rows = decode_runs(reply)?;
    if json {
        return super::emit_json(&rows);
    }
    for line in format_runs(&rows) {
        thegn_core::outln!("{line}");
    }
    Ok(())
}

/// The `runs` rows of an `automations.runs` reply. The reply is owned, so the
/// array is moved out of it rather than cloned row by row before decoding.
fn decode_runs(mut reply: serde_json::Value) -> Result<Vec<RunView>> {
    let runs = reply
        .get_mut("runs")
        .map(serde_json::Value::take)
        .unwrap_or_else(|| serde_json::json!([]));
    serde_json::from_value(runs).context("decode automation runs")
}

/// The runs table: time, rule, trigger, cap, outcome, autonomy, error.
fn format_runs(rows: &[RunView]) -> Vec<String> {
    if rows.is_empty() {
        return vec!["No automation runs recorded.".into()];
    }
    let mut out = vec![format!(
        "{:<19}  {:<24} {:<18} {:<16} {:<10} {:<8} {:<34} {}",
        "TIME", "RULE", "TRIGGER", "CAP", "OUTCOME", "AUTONOMY", "CAPABILITY", "ERROR"
    )];
    for row in rows {
        let time = chrono::DateTime::from_timestamp(row.started_at, 0)
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_else(|| row.started_at.to_string());
        let error = row
            .error
            .as_deref()
            .or(row.skip_reason.as_deref())
            .unwrap_or("-")
            .replace(['\n', '\r'], " ");
        let capability = row
            .headless_capability_code
            .map(thegn_core::agent_task::HeadlessCapabilityCode::as_str)
            .unwrap_or("-");
        // Action errors carry provider/tool output; make every cell inert
        // before it reaches the terminal.
        let cell = |s: &str| thegn_core::terminal_text::display_text(s).into_owned();
        out.push(format!(
            "{:<19}  {:<24} {:<18} {:<16} {:<10} {:<8} {:<34} {}",
            time,
            cell(&row.rule_id),
            cell(&row.trigger_kind),
            cell(&row.action_cap),
            cell(&row.outcome),
            cell(row.autonomy.as_deref().unwrap_or("-")),
            cell(capability),
            cell(&error)
        ));
    }
    out
}

/// `review`, or `review (capped from merge)` when policy lowered it.
fn autonomy_cell(declared: Option<&str>, effective: Autonomy) -> String {
    match declared.map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) if d != effective.as_str() => {
            format!("{} (capped from {d})", effective.as_str())
        }
        _ => effective.as_str().to_string(),
    }
}

fn schedule_cell(schedule: Option<&Schedule>) -> Option<String> {
    match schedule? {
        Schedule::Cron(spec) => Some(format!("cron {}", spec.source)),
        Schedule::Every { secs } => Some(format!("every {secs}s")),
    }
}

fn list(cfg: &Config, json: bool) -> Result<()> {
    use thegn_core::store::AutomationRuleStore;
    let effective = cfg.effective_automations();
    let compiled = effective
        .compiled_rules()
        .map_err(|errors| anyhow::anyhow!(errors.join("\n")))?;
    let db = thegn_core::db::Db::open().ok();
    let names: Vec<String> = compiled.iter().map(|r| r.id.clone()).collect();
    // b155 (6c): armed escalations compile; unarmed ones are listed as
    // awaiting the owner's approval rather than hidden.
    let (lead_rules, awaiting) = db
        .as_ref()
        .map(|db| {
            let stored = db.lead_rules().unwrap_or_default();
            let armed = crate::automation_arming::armed_set(db, thegn_core::util::now_ms());
            let (rules, invalid) =
                thegn_core::automation_authoring::compile_lead_rows_armed(&stored, &names, &armed);
            (rules, awaiting_rows(&stored, invalid))
        })
        .unwrap_or_default();
    let daemon_available = db.as_ref().is_some_and(|db| {
        thegn_svc::control::client::discover(
            db,
            &crate::daemon::scope_key(),
            thegn_core::util::now().saturating_mul(1_000),
        )
        .is_some()
    });
    let declared: std::collections::HashMap<String, String> = effective
        .rules
        .iter()
        .filter_map(|r| Some((r.name.trim().to_string(), r.autonomy.clone()?)))
        .collect();
    let paused = db
        .as_ref()
        .is_some_and(|db| thegn_core::automation_control::paused(db));
    let rows: Vec<RuleRow> = compiled
        .into_iter()
        .map(|rule| (rule, false))
        .chain(lead_rules.into_iter().map(|rule| (rule, true)))
        .map(|(rule, is_lead)| {
            let recent_outcome = db
                .as_ref()
                .and_then(|db| db.automation_runs(Some(&rule.id), 1).ok())
                .and_then(|rows| rows.into_iter().next())
                .map(|row| row.outcome);
            let name = rule.id.clone();
            RuleRow {
                name: rule.id,
                enabled: rule.enabled,
                trusted_layer: if is_lead {
                    "lead"
                } else if cfg.active_profile().is_some() {
                    "global+profile"
                } else {
                    "global"
                },
                event: rule.event.as_str().to_string(),
                action: rule.action.cap.clone(),
                schedule: schedule_cell(rule.schedule.as_ref()),
                autonomy: autonomy_cell(
                    if is_lead {
                        None
                    } else {
                        declared.get(&name).map(String::as_str)
                    },
                    rule.autonomy,
                ),
                inert_reason: inert_reason(
                    effective.enabled,
                    rule.enabled,
                    rule.event,
                    &rule.action.cap,
                    cfg.daemon.enabled,
                    daemon_available,
                ),
                recent_outcome,
            }
        })
        .chain(awaiting)
        .collect();
    if json {
        return super::emit_json(&rows);
    }
    if paused {
        thegn_core::outln!("PAUSED: automations are paused (`thegn automations resume`)");
    }
    if rows.is_empty() {
        thegn_core::outln!("No trusted automation rules configured.");
        return Ok(());
    }
    for row in rows {
        let status = row.inert_reason.as_deref().unwrap_or("active");
        let recent = row.recent_outcome.as_deref().unwrap_or("never");
        thegn_core::outln!(
            "{:<24} {:<20} -> {:<16}  autonomy: {} · schedule: {} · {} · recent: {}",
            row.name,
            row.event,
            row.action,
            row.autonomy,
            row.schedule.as_deref().unwrap_or("-"),
            status,
            recent
        );
    }
    Ok(())
}

/// The stored Lead rules waiting for their arming approval, as list rows
/// whose inert column names the approval to grant. Other invalid rows stay
/// out of this list (`automations.list` over the daemon shows them).
fn awaiting_rows(
    stored: &[thegn_core::store::LeadRuleRow],
    invalid: Vec<(String, Vec<String>)>,
) -> Vec<RuleRow> {
    use thegn_core::automation_authoring as authoring;
    invalid
        .into_iter()
        .filter(|(_, errors)| authoring::is_awaiting_arming(errors))
        .filter_map(|(id, mut errors)| {
            let row = stored.iter().find(|row| row.id == id)?;
            let body: thegn_core::config_automations::AutomationRuleConfig =
                serde_json::from_str(&row.body_json).ok()?;
            let requested = authoring::needs_arming(&body)?;
            let (event, action) = authoring::stored_shape(&row.body_json);
            Some(RuleRow {
                name: id,
                enabled: row.enabled,
                trusted_layer: "lead",
                event,
                action,
                schedule: None,
                autonomy: format!("propose (asks for {})", requested.as_str()),
                inert_reason: errors.pop(),
                recent_outcome: None,
            })
        })
        .collect()
}

fn inert_reason(
    automations_enabled: bool,
    rule_enabled: bool,
    event: thegn_core::automation::AutomationEventKind,
    action: &str,
    daemon_enabled: bool,
    daemon_available: bool,
) -> Option<String> {
    if !automations_enabled {
        return Some("automations disabled".into());
    }
    if !rule_enabled {
        return Some("rule disabled".into());
    }
    if !daemon_enabled && event == thegn_core::automation::AutomationEventKind::ScheduleDue {
        return Some("schedule_due needs the daemon".into());
    }
    let daemon_trigger = matches!(
        event,
        thegn_core::automation::AutomationEventKind::AgentNeedsYou
            | thegn_core::automation::AutomationEventKind::AgentFinished
            | thegn_core::automation::AutomationEventKind::AgentFailed
            | thegn_core::automation::AutomationEventKind::WorktreeIdle
    );
    if !daemon_enabled {
        return Some(if daemon_trigger {
            format!(
                "daemon disabled: {} trigger and {action} action are inert",
                event.as_str()
            )
        } else {
            format!("daemon disabled: {action} action is inert")
        });
    }
    if !daemon_available {
        return Some(if daemon_trigger {
            format!(
                "daemon unavailable: {} trigger and {action} action are inert",
                event.as_str()
            )
        } else {
            format!("daemon unavailable: {action} action is inert")
        });
    }
    None
}

fn test(
    cfg: &Config,
    rule_name: &str,
    inline: Option<String>,
    fixture: Option<PathBuf>,
    at: Option<i64>,
    json: bool,
) -> Result<()> {
    let raw = match (inline, fixture) {
        (Some(raw), None) => raw,
        (None, Some(path)) => read_fixture_file(&path)?,
        _ => unreachable!("clap enforces exactly one fixture source"),
    };
    let event: AutomationEvent =
        serde_json::from_str(&raw).context("parse automation event fixture")?;
    event
        .validate_required_facts()
        .map_err(anyhow::Error::msg)?;
    let effective = cfg.effective_automations();
    let rules = effective
        .compiled_rules()
        .map_err(|errors| anyhow::anyhow!(errors.join("\n")))?;
    let rule = rules
        .into_iter()
        .find(|rule| rule.id == rule_name)
        .with_context(|| format!("automation rule {rule_name:?} not found"))?;
    let decisions = evaluate(
        std::slice::from_ref(&rule),
        &event,
        &EvaluationState::new(),
        at.unwrap_or(event.occurred_at),
    );
    if json {
        return super::emit_json(&serde_json::json!({
            "rule": rule_name,
            "event": event,
            "decisions": decisions,
            "executed": false,
        }));
    }
    if decisions.is_empty() {
        thegn_core::outln!("{rule_name}: no match (dry run; nothing executed)");
    } else {
        for decision in decisions {
            match decision {
                EvaluationDecision::Planned(action) => thegn_core::outln!(
                    "{}: planned {} {:?} (dry run; nothing executed)",
                    action.rule_id,
                    action.cap,
                    action.params
                ),
                EvaluationDecision::Skipped {
                    rule_id, reason, ..
                } => {
                    thegn_core::outln!("{rule_id}: skipped {reason:?} (dry run)")
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config_automations::{
        AutomationActionConfig, AutomationRuleConfig, AutomationsConfig,
    };

    #[test]
    fn rule_decodes_from_toml_and_json() {
        let t = decode_rule(
            "name = \"r\"\nwhen = \"agent_finished\"\n[then]\ncap = \"notify.push\"\n",
            false,
        )
        .unwrap();
        assert_eq!(t["then"]["cap"], "notify.push");
        let j = decode_rule(r#"{"name":"r","when":"agent_finished"}"#, true).unwrap();
        assert_eq!(j["name"], "r");
        assert!(decode_rule("[1]", true).is_err());
        assert!(decode_rule("not = [", false).is_err());
    }

    #[test]
    fn rule_file_over_64k_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.toml");
        std::fs::write(&big, vec![b'#'; 64 * 1024 + 1]).unwrap();
        assert!(read_rule_file(&big).is_err());
        let ok = dir.path().join("ok.toml");
        std::fs::write(&ok, "a = 1").unwrap();
        assert_eq!(read_rule_file(&ok).unwrap(), "a = 1");
    }

    #[test]
    fn fixture_file_over_64k_is_refused_before_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.json");
        std::fs::write(&big, vec![b' '; 64 * 1024 + 1]).unwrap();
        let err = test(&Config::default(), "any", None, Some(big), None, true)
            .expect_err("oversized fixture must be refused");
        assert!(format!("{err:#}").contains("exceeds"), "{err:#}");
    }

    #[test]
    fn awaiting_rows_list_unarmed_escalations_only() {
        use thegn_core::automation_authoring::awaiting_arming_reason;
        let stored = vec![
            thegn_core::store::LeadRuleRow {
                id: "lead:start".into(),
                body_json: serde_json::json!({
                    "name": "lead:start",
                    "when": "issue_matched",
                    "autonomy": "merge",
                    "then": {"cap": "pipeline.start", "stage": "code", "agent": "codex"}
                })
                .to_string(),
                enabled: true,
                ..Default::default()
            },
            thegn_core::store::LeadRuleRow {
                id: "lead:bad".into(),
                body_json: "{}".into(),
                ..Default::default()
            },
        ];
        let invalid = vec![
            (
                "lead:start".to_string(),
                vec![awaiting_arming_reason("lead:start")],
            ),
            ("lead:bad".to_string(), vec!["not a rule".to_string()]),
            (
                "lead:gone".to_string(),
                vec![awaiting_arming_reason("lead:gone")],
            ),
        ];
        let rows = awaiting_rows(&stored, invalid);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "lead:start");
        assert_eq!(rows[0].action, "pipeline.start");
        assert_eq!(rows[0].autonomy, "propose (asks for merge)");
        assert_eq!(
            rows[0].inert_reason.as_deref(),
            Some("awaiting owner approval (rule:lead:start arm)")
        );
    }

    #[test]
    fn add_arg_parsing_requires_exactly_one_source() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(subcommand)]
            action: Action,
        }
        use clap::Parser;
        assert!(Cli::try_parse_from(["x", "add"]).is_err());
        assert!(Cli::try_parse_from(["x", "add", "--file", "a", "--json", "{}"]).is_err());
        assert!(Cli::try_parse_from(["x", "add", "--file", "a.toml"]).is_ok());
        assert!(Cli::try_parse_from(["x", "add", "--json", "{}"]).is_ok());
        assert!(Cli::try_parse_from(["x", "runs", "r", "--limit", "5", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["x", "rm"]).is_err());
        assert!(Cli::try_parse_from(["x", "pause"]).is_ok());
        assert!(Cli::try_parse_from(["x", "resume"]).is_ok());
        assert!(Cli::try_parse_from(["x", "pause", "--kill-sessions", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["x", "pause", "--keep-sessions"]).is_err());
    }

    #[test]
    fn both_pause_verbs_build_the_same_request() {
        use clap::Parser;
        #[derive(clap::Parser)]
        struct Auto {
            #[command(subcommand)]
            action: Action,
        }
        #[derive(clap::Parser)]
        struct Lead {
            #[command(subcommand)]
            action: crate::cmd::lead::Action,
        }
        let auto = |args: &[&str]| {
            pause_args(&Auto::try_parse_from(args).unwrap().action).expect("automations pause")
        };
        let lead = |args: &[&str]| {
            crate::cmd::lead::pause_args(&Lead::try_parse_from(args).unwrap().action)
                .expect("lead pause")
        };
        assert_eq!(
            lead(&["x", "pause"]),
            auto(&["x", "pause", "--kill-sessions"])
        );
        assert_eq!(
            lead(&["x", "pause", "--keep-sessions"]),
            auto(&["x", "pause"])
        );
        assert_eq!(
            lead(&["x", "pause", "--json"]),
            auto(&["x", "pause", "--kill-sessions", "--json"])
        );
    }

    #[test]
    fn pause_and_resume_help_name_the_lead_aliases() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(subcommand)]
            action: Action,
        }
        let cmd = <Cli as clap::CommandFactory>::command();
        let about = |name: &str| {
            cmd.find_subcommand(name)
                .unwrap()
                .get_about()
                .unwrap()
                .to_string()
        };
        assert!(about("pause").contains("thegn lead pause"));
        assert!(about("resume").contains("thegn lead resume"));
    }

    #[test]
    fn runs_table_has_header_rows_and_empty_note() {
        assert_eq!(format_runs(&[])[0], "No automation runs recorded.");
        let row = RunView {
            rule_id: "r1".into(),
            trigger_kind: "schedule_due".into(),
            action_cap: "notify.push".into(),
            outcome: "failed".into(),
            error: Some("a\nb".into()),
            autonomy: Some("review".into()),
            headless_capability_code: Some(
                thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform,
            ),
            ..Default::default()
        };
        let lines = format_runs(&[row]);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("AUTONOMY"));
        assert!(lines[0].contains("CAPABILITY"));
        assert!(lines[1].contains("r1") && lines[1].contains("review"));
        assert!(lines[1].contains("unsupported_headless_platform"));
        assert!(lines[1].ends_with("a b"));
    }

    #[test]
    fn runs_reply_decodes_rows_and_tolerates_a_missing_list() {
        let rows = decode_runs(serde_json::json!({
            "runs": [
                {"rule_id": "r1", "outcome": "ok", "started_at": 5, "extra": true},
                {"rule_id": "r2", "error": "boom"}
            ]
        }))
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].rule_id, "r1");
        assert_eq!(rows[0].started_at, 5);
        assert_eq!(rows[1].error.as_deref(), Some("boom"));
        assert!(decode_runs(serde_json::json!({})).unwrap().is_empty());
        let err = decode_runs(serde_json::json!({"runs": "nope"})).unwrap_err();
        assert!(format!("{err:#}").contains("decode automation runs"));

        let rule_id = "r1".repeat(1024);
        let rule_id_ptr = rule_id.as_ptr();
        let mut reply = serde_json::json!({
            "runs": [{"rule_id": "", "outcome": "ok", "started_at": 5}]
        });
        *reply
            .get_mut("runs")
            .and_then(|runs| runs.get_mut(0))
            .and_then(|run| run.get_mut("rule_id"))
            .expect("rule_id slot") = serde_json::Value::String(rule_id);
        let rows = decode_runs(reply).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].rule_id.as_ptr(), rule_id_ptr);
    }

    #[test]
    fn runs_table_makes_terminal_controls_inert() {
        let row = RunView {
            rule_id: "r\u{1b}[2J".into(),
            outcome: "failed".into(),
            error: Some("tool said \u{1b}]52;c;SGVsbG8=\u{7} \u{9d}x\u{202e}".into()),
            ..Default::default()
        };
        let lines = format_runs(&[row]);
        assert!(!lines[1].contains('\u{1b}'), "{:?}", lines[1]);
        assert!(!lines[1].contains('\u{7}'));
        assert!(!lines[1].contains('\u{9d}'));
        assert!(!lines[1].contains('\u{202e}'));
        assert!(lines[1].contains("tool said"));
    }

    #[test]
    fn autonomy_cell_notes_a_cap_and_schedule_inert_reason() {
        assert_eq!(autonomy_cell(None, Autonomy::Review), "review");
        assert_eq!(
            autonomy_cell(Some("merge"), Autonomy::Review),
            "review (capped from merge)"
        );
        let reason = inert_reason(
            true,
            true,
            thegn_core::automation::AutomationEventKind::ScheduleDue,
            "notify.push",
            false,
            false,
        );
        assert_eq!(reason.as_deref(), Some("schedule_due needs the daemon"));
    }

    #[test]
    fn dry_run_evaluates_without_opening_a_store() {
        let cfg = Config {
            automations: AutomationsConfig {
                enabled: true,
                rules: vec![AutomationRuleConfig {
                    name: "say-done".into(),
                    when: "agent_finished".into(),
                    then: AutomationActionConfig {
                        cap: "notify.push".into(),
                        body: Some("{message}".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let fixture = serde_json::json!({
            "id": "evt-1",
            "occurred_at": 10,
            "key": "session:s1:done",
            "kind": "agent_finished",
            "workspace": null,
            "repo": null,
            "worktree": "/tmp/wt",
            "branch": null,
            "agent_role": null,
            "priority": "Notice",
            "source_ref": null,
            "message": "finished",
            "session_id": "s1",
            "pr_checks_passed": null,
            "pr_review_requested": null,
            "pr_merged": null,
            "origin": null
        });
        test(
            &cfg,
            "say-done",
            Some(fixture.to_string()),
            None,
            None,
            true,
        )
        .unwrap();
    }

    #[test]
    fn help_qualifies_database_open_side_effects_for_list() {
        let help = include_str!("../../../../docs/help/automations.md");
        assert!(help.contains("Opening the database may create or migrate"));
        assert!(help.contains("startup pruning may update state"));
        assert!(help.contains("only the list queries themselves are\nread-only"));
    }
}
