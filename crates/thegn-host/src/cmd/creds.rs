//! Local, value-free projection of configured credentials and their audit log.

use anyhow::{Result, bail};
use serde::Serialize;
use thegn_core::{config::Config, db::Db, secret_scan, util};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List configured credential references with location and consumer.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show one credential by config path or consumer name.
    Show {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Show value-free credential audit events from the last day by default.
    Audit {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        since: Option<String>,
    },
}

#[derive(Debug, Serialize)]
struct CredentialRow {
    name: String,
    kind: String,
    #[serde(rename = "where")]
    where_: String,
    used_by: String,
    present: bool,
}

fn rows(cfg: &Config) -> Vec<CredentialRow> {
    secret_scan::secret_refs(cfg)
        .into_iter()
        .map(|field| CredentialRow {
            name: field.path,
            kind: field.reference.backend_kind().to_string(),
            where_: field.reference.audit_name(),
            used_by: field.consumer,
            present: crate::secret::present(&field.reference),
        })
        .collect()
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::List { json } => {
            let rows = rows(cfg);
            if json {
                crate::cmd::emit_json(&rows)
            } else if rows.is_empty() {
                crate::outln!("no configured credentials");
                Ok(())
            } else {
                crate::outln!("NAME  KIND  WHERE  USED BY  HEALTH");
                for row in rows {
                    crate::outln!(
                        "{}  {}  {}  {}  {}",
                        row.name,
                        row.kind,
                        row.where_,
                        row.used_by,
                        if row.present { "present" } else { "missing" }
                    );
                }
                Ok(())
            }
        }
        Action::Show { name, json } => {
            let found: Vec<_> = rows(cfg)
                .into_iter()
                .filter(|row| row.name == name || row.used_by == name)
                .collect();
            if found.is_empty() {
                return Err(crate::cmd::NotFound(format!("credential {name}")).into());
            }
            if json {
                crate::cmd::emit_json(&found)
            } else {
                for row in found {
                    crate::outln!(
                        "{}: {} at {}; used by {}; {}",
                        row.name,
                        row.kind,
                        row.where_,
                        row.used_by,
                        if row.present { "present" } else { "missing" }
                    );
                }
                Ok(())
            }
        }
        Action::Audit { json, since } => {
            let span = parse_since(since.as_deref())?;
            let db = Db::open()?;
            let events = db.credential_audit(util::now().saturating_sub(span), 1000)?;
            if json {
                crate::cmd::emit_json(&events)
            } else if events.is_empty() {
                crate::outln!("no credential audit events in the selected period");
                Ok(())
            } else {
                for event in events {
                    crate::outln!(
                        "{}  {}  {}  {}  {}",
                        event.at,
                        event.actor,
                        event.action,
                        event.credential_id.as_deref().unwrap_or("-"),
                        event.outcome
                    );
                }
                Ok(())
            }
        }
    }
}

fn parse_since(value: Option<&str>) -> Result<i64> {
    let Some(value) = value else {
        return Ok(24 * 60 * 60);
    };
    let (digits, unit) = ["m", "h", "d"]
        .into_iter()
        .find_map(|unit| value.strip_suffix(unit).map(|digits| (digits, unit)))
        .ok_or_else(|| anyhow::anyhow!("--since must use m, h, or d (for example 1d)"))?;
    let amount: i64 = digits
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid --since value: {value}"))?;
    if amount <= 0 {
        bail!("--since must be greater than zero");
    }
    let multiplier = match unit {
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => bail!("--since must use m, h, or d (for example 1d)"),
    };
    Ok(amount.saturating_mul(multiplier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_literal_rows_use_redacted_location_names() {
        let cfg: Config = toml::from_str(
            "[[issues.issue_accounts]]\nname='sample'\nprovider='linear'\ntoken='fixture-secret-value'\n",
        )
        .unwrap();
        let serialized = format!("{}", serde_json::to_value(&rows(&cfg)).unwrap());
        assert!(!serialized.contains("fixture-secret-value"));
        assert!(serialized.contains("literal:"));
    }

    #[test]
    fn since_parser_accepts_documented_units_and_rejects_invalid_values() {
        assert_eq!(parse_since(Some("2h")).unwrap(), 7200);
        assert!(parse_since(Some("1w")).is_err());
        assert!(parse_since(Some("-1d")).is_err());
    }
}
